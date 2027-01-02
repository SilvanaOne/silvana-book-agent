//! Helpers shared by unit tests.

use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

use tokio_stream::{Stream, StreamExt};
use tonic::codec::{Codec, DecodeBuf, Decoder, EncodeBuf, Encoder};
use tonic::codegen::http;
use tonic::{Response, Status};

/// The synchronizer the transactions built in tests run on, as a physical id of it.
pub(crate) const SYNCHRONIZER: &str = "global-domain::1220c0ffee::37-8";

/// The logical synchronizer of the captured records.
pub(crate) const CAPTURED_SYNCHRONIZER: &str =
    "global-domain::1220be58c29e65de40bf273be1dc2b266d43a9a002ea5b18955aeef7aac881bb471a";

/// An agent on [`SYNCHRONIZER`]: linked (`strict_all`) or not, under `setting`.
pub(crate) fn verify_mode(strict_all: bool, setting: tx_verifier::VerifySetting) -> tx_verifier::VerifyMode {
    tx_verifier::VerifyMode {
        strict_all,
        setting,
        synchronizer: tx_verifier::Synchronizer::expected(SYNCHRONIZER),
        packages: Default::default(),
    }
}

/// Signing settings on [`SYNCHRONIZER`], else the defaults.
pub(crate) fn signing_settings() -> crate::control::SigningSettings {
    crate::control::SigningSettings {
        synchronizer: tx_verifier::Synchronizer::expected(SYNCHRONIZER),
        ..Default::default()
    }
}

/// A transaction of `party` alone on [`SYNCHRONIZER`] that is one exercise of `choice` on
/// `AtomicDVP:<entity>` contract `cid`, of `package_id`, with argument `chosen`.
fn atomic_root(party: &str, entity: &str, choice: &str, cid: &str, package_id: &str, chosen: tx_verifier::decode::canton_proto::com::daml::ledger::api::v2::Value) -> Vec<u8> {
    use prost::Message;
    use tx_verifier::decode::canton_proto::com::daml::ledger::api::v2 as v2;
    use v2::interactive::daml_transaction::{Node, NodeSeed, node::VersionedNode};
    use v2::interactive::metadata::SubmitterInfo;
    use v2::interactive::transaction::v1::{Exercise, Node as V1Node, node::NodeType};
    use v2::interactive::{DamlTransaction, Metadata, PreparedTransaction};
    let root = Exercise {
        lf_version: "2.1".into(),
        contract_id: cid.into(),
        package_name: "atomic-dvp".into(),
        template_id: Some(v2::Identifier {
            package_id: package_id.into(),
            module_name: "AtomicDVP".into(),
            entity_name: entity.into(),
        }),
        acting_parties: vec![party.to_string()],
        choice_id: choice.into(),
        chosen_value: Some(chosen),
        consuming: false,
        ..Default::default()
    };
    let node = Node {
        node_id: "0".into(),
        versioned_node: Some(VersionedNode::V1(V1Node { node_type: Some(NodeType::Exercise(root)) })),
    };
    PreparedTransaction {
        transaction: Some(DamlTransaction {
            version: "2.1".into(),
            roots: vec!["0".into()],
            nodes: vec![node],
            node_seeds: vec![NodeSeed { node_id: 0, seed: vec![1; 32] }],
        }),
        metadata: Some(Metadata {
            submitter_info: Some(SubmitterInfo { act_as: vec![party.to_string()], command_id: "cmd-1".into() }),
            synchronizer_id: SYNCHRONIZER.into(),
            ..Default::default()
        }),
    }
    .encode_to_vec()
}

/// A transaction of `lp` alone on [`SYNCHRONIZER`] that is one `AtomicDVPService_IssueTickets`
/// creating no ticket: its structure passes, and the ticket-count check, a field check, finds
/// that it issues none, which only enforce refuses. Its package id `pkg` cannot be read.
pub(crate) fn tickets_transaction(lp: &str) -> Vec<u8> {
    tickets_transaction_in(lp, "pkg")
}

/// [`tickets_transaction`] of package `package_id`.
pub(crate) fn tickets_transaction_in(lp: &str, package_id: &str) -> Vec<u8> {
    let unit = tx_verifier::decode::canton_proto::com::daml::ledger::api::v2::Value {
        sum: Some(tx_verifier::decode::canton_proto::com::daml::ledger::api::v2::value::Sum::Unit(())),
    };
    atomic_root(lp, "AtomicDVPService", "AtomicDVPService_IssueTickets", "00", package_id, unit)
}

/// A transaction of `user` alone on [`SYNCHRONIZER`] that is one `AtomicDVP_Settle` of venue
/// `venue_cid`, a buy of quote `q-1` with no inputs, fees or venue: its structure passes, and
/// its field checks find what it lacks, which only enforce refuses.
pub(crate) fn settle_transaction(user: &str, venue_cid: &str) -> Vec<u8> {
    use tx_verifier::decode::canton_proto::com::daml::ledger::api::v2 as v2;
    use v2::value::Sum;
    let val = |sum: Sum| v2::Value { sum: Some(sum) };
    let record = |fields: Vec<(&str, v2::Value)>| {
        let fields = fields.into_iter().map(|(label, value)| v2::RecordField { label: label.into(), value: Some(value) });
        val(Sum::Record(v2::Record { record_id: None, fields: fields.collect() }))
    };
    let quote = record(vec![
        ("side", val(Sum::Enum(v2::Enum { enum_id: None, constructor: "Buy".into() }))),
        ("quoteId", val(Sum::Text("q-1".into()))),
        ("ticketId", val(Sum::Text(String::new()))),
        ("user", val(Sum::Party(user.into()))),
        ("baseAmount", val(Sum::Numeric("5.0".into()))),
        ("quoteAmount", val(Sum::Numeric("25.0".into()))),
        ("validUntilMicros", val(Sum::Int64(0))),
    ]);
    let empty = || val(Sum::List(v2::List { elements: vec![] }));
    let chosen = record(vec![("quote", quote), ("lpInputHoldingCids", empty()), ("userInputHoldingCids", empty())]);
    atomic_root(user, "AtomicDVP", "AtomicDVP_Settle", venue_cid, "pkg", chosen)
}

/// Held by tests that set the process-wide forecast in `agent_logic::forecast` or whose result it changes.
pub(crate) static OVERLOAD_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// A second live dispatcher keeps callsite interest from being cached as "never".
fn keep_callsite_interest() {
    static KEEP: std::sync::OnceLock<tracing::Dispatch> = std::sync::OnceLock::new();
    KEEP.get_or_init(|| {
        tracing::Dispatch::new(tracing_subscriber::fmt().with_writer(std::io::sink).finish())
    });
}

/// Format WARN events on this thread until the guard drops; tracing formats
/// arguments only for enabled levels, so tests of log formatting need this.
pub(crate) fn warn_logging() -> tracing::subscriber::DefaultGuard {
    keep_callsite_interest();
    tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_writer(std::io::sink)
            .with_max_level(tracing::Level::WARN)
            .finish(),
    )
}

/// Collects formatted log output for assertions.
#[derive(Clone, Default)]
pub(crate) struct LogBuf(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for LogBuf {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        agent_logic::sync::lock(&self.0).extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogBuf {
    type Writer = LogBuf;
    fn make_writer(&'a self) -> LogBuf {
        self.clone()
    }
}

impl LogBuf {
    /// Capture this thread's events at `level` and above until the guard drops.
    pub(crate) fn capture(&self, level: tracing::Level) -> tracing::subscriber::DefaultGuard {
        keep_callsite_interest();
        tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_writer(self.clone())
                .with_ansi(false)
                .with_max_level(level)
                .finish(),
        )
    }

    pub(crate) fn count(&self, needle: &str) -> usize {
        String::from_utf8_lossy(&agent_logic::sync::lock(&self.0)).matches(needle).count()
    }
}

/// A port that refuses connections.
pub(crate) fn refused_url() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    format!("http://127.0.0.1:{port}")
}

/// How the fake ledger answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Fake {
    /// Unary calls get one empty message; streams send two and end.
    Answer,
    /// Unary calls never answer; streams send two messages, then stall.
    Stall,
    /// Unary calls answer like `Answer` after this delay; streams as `Answer`.
    Slow(std::time::Duration),
    /// Unary calls answer; streams send two messages, then stall.
    StreamStall,
    /// Unary calls answer; streams send two messages, then fail.
    StreamFail,
    /// Unary calls answer; streams are refused before any message.
    StreamRefuse,
    /// GetLedgerEnd answers offset 7 and GetUpdates one checkpoint at offset 50; the rest as `Answer`.
    Progress,
    /// GetPrepaidTrafficBalance and GetBalances (one CC holding) answer these amounts; the rest as `Answer`.
    Balances { balance: &'static str, available: &'static str, cc: &'static str },
    /// GetAgentConfig answers this env template; the rest as `Answer`.
    Config(&'static str),
}

/// The services of the fake ledger alone, for another server.
pub(crate) fn fake_services(mode: Fake) -> tonic::service::Routes {
    tonic::service::Routes::new(FakeService { mode, calls: CallLog::default() })
}

/// Append protobuf varint `v` to `out`.
fn varint(mut v: usize, out: &mut Vec<u8>) {
    loop {
        let byte = (v & 0x7F) as u8;
        v >>= 7;
        if v == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

/// A length-delimited protobuf field.
fn bytes_field(field: u8, value: &[u8]) -> Vec<u8> {
    let mut out = vec![(field << 3) | 2];
    varint(value.len(), &mut out);
    out.extend_from_slice(value);
    out
}

/// GetPrepaidTrafficBalanceResponse with no credit and zero lifetime totals.
fn prepaid_balance(balance: &str, available: &str) -> Vec<u8> {
    [(1, balance), (2, "0"), (3, available), (4, "0"), (5, "0")]
        .into_iter()
        .flat_map(|(field, value)| bytes_field(field, value.as_bytes()))
        .collect()
}

/// GetBalancesResponse with one Canton Coin holding of `cc`.
fn cc_balances(cc: &str) -> Vec<u8> {
    let mut holding = bytes_field(1, b"Amulet");
    holding.extend(bytes_field(3, cc.as_bytes()));
    holding.extend([0x30, 0x01]);
    bytes_field(1, &holding)
}

/// GetLedgerEndResponse { offset: 7 }.
const LEDGER_END_7: [u8; 2] = [0x08, 0x07];
/// GetUpdatesResponse { offset_checkpoint: { offset: 50 } }.
const CHECKPOINT_50: [u8; 4] = [0x12, 0x02, 0x08, 0x32];

type CallLog = std::sync::Arc<std::sync::Mutex<Vec<String>>>;

/// A DAppProviderService fake. Empty messages decode as default responses,
/// so callers see empty lists and default fields.
pub(crate) struct FakeLedger {
    pub(crate) url: String,
    server: tokio::task::JoinHandle<()>,
    calls: CallLog,
    connections: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl FakeLedger {
    pub(crate) async fn start(mode: Fake) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let calls = CallLog::default();
        let service = FakeService { mode, calls: calls.clone() };
        let connections = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let accepted = connections.clone();
        let incoming = tokio_stream::wrappers::TcpListenerStream::new(listener).map(move |conn| {
            if conn.is_ok() {
                accepted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            conn
        });
        let server = tokio::spawn(async move {
            let _ = tonic::transport::Server::builder()
                .add_service(service)
                .serve_with_incoming(incoming)
                .await;
        });
        Self { url, server, calls, connections }
    }

    /// TCP connections accepted so far.
    pub(crate) fn connections(&self) -> usize {
        self.connections.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// How many requests the fake has received for `method`, e.g. "GetLedgerEnd".
    pub(crate) fn calls(&self, method: &str) -> usize {
        let suffix = format!("/{method}");
        agent_logic::sync::lock(&self.calls).iter().filter(|p| p.ends_with(&suffix)).count()
    }

    /// Stop listening, so new connections are refused.
    pub(crate) async fn stop(self) {
        self.server.abort();
        let _ = self.server.await;
    }
}

/// Writes pre-encoded message bytes and reads any message as `()`.
#[derive(Clone, Copy, Default)]
pub(crate) struct RawCodec;
pub(crate) struct RawEncoder;
/// Reads any message as `()`.
pub(crate) struct UnitDecoder;

impl Encoder for RawEncoder {
    type Item = Vec<u8>;
    type Error = Status;
    fn encode(&mut self, item: Vec<u8>, dst: &mut EncodeBuf<'_>) -> Result<(), Status> {
        use tokio::io::AsyncReadExt;
        let mut rest = item.as_slice();
        let mut cx = Context::from_waker(std::task::Waker::noop());
        while !rest.is_empty() {
            let mut copy = std::pin::pin!(rest.read_buf(dst));
            if !matches!(copy.as_mut().poll(&mut cx), Poll::Ready(Ok(n)) if n > 0) {
                return Err(Status::internal("short write"));
            }
        }
        Ok(())
    }
}

impl Decoder for UnitDecoder {
    type Item = ();
    type Error = Status;
    fn decode(&mut self, _: &mut DecodeBuf<'_>) -> Result<Option<()>, Status> {
        Ok(Some(()))
    }
}

impl Codec for RawCodec {
    type Encode = Vec<u8>;
    type Decode = ();
    type Encoder = RawEncoder;
    type Decoder = UnitDecoder;
    fn encoder(&mut self) -> RawEncoder {
        RawEncoder
    }
    fn decoder(&mut self) -> UnitDecoder {
        UnitDecoder
    }
}

type RawStream = Pin<Box<dyn Stream<Item = Result<Vec<u8>, Status>> + Send>>;

struct Streams {
    mode: Fake,
    head: Vec<Vec<u8>>,
}

impl tonic::server::ServerStreamingService<()> for Streams {
    type Response = Vec<u8>;
    type ResponseStream = RawStream;
    type Future = tonic::codegen::BoxFuture<Response<RawStream>, Status>;
    fn call(&mut self, _: tonic::Request<()>) -> Self::Future {
        let mode = self.mode;
        let head = tokio_stream::iter(self.head.clone().into_iter().map(Ok::<Vec<u8>, Status>));
        Box::pin(async move {
            let stream: RawStream = match mode {
                Fake::Answer | Fake::Slow(_) | Fake::Progress | Fake::Balances { .. } | Fake::Config(_) => Box::pin(head),
                Fake::Stall | Fake::StreamStall => Box::pin(head.chain(tokio_stream::pending())),
                Fake::StreamFail => Box::pin(head.chain(tokio_stream::iter([Err(Status::internal("boom"))]))),
                Fake::StreamRefuse => return Err(Status::internal("refused")),
            };
            Ok(Response::new(stream))
        })
    }
}

struct Unary {
    mode: Fake,
    reply: Vec<u8>,
}

impl tonic::server::UnaryService<()> for Unary {
    type Response = Vec<u8>;
    type Future = tonic::codegen::BoxFuture<Response<Vec<u8>>, Status>;
    fn call(&mut self, _: tonic::Request<()>) -> Self::Future {
        let (mode, reply) = (self.mode, self.reply.clone());
        Box::pin(async move {
            match mode {
                Fake::Stall => std::future::pending::<()>().await,
                Fake::Slow(delay) => tokio::time::sleep(delay).await,
                Fake::Answer
                | Fake::StreamStall
                | Fake::StreamFail
                | Fake::StreamRefuse
                | Fake::Progress
                | Fake::Balances { .. }
                | Fake::Config(_) => {}
            }
            Ok(Response::new(reply))
        })
    }
}

#[derive(Clone)]
struct FakeService {
    mode: Fake,
    calls: CallLog,
}

impl tonic::server::NamedService for FakeService {
    const NAME: &'static str = "silvana.ledger.v1.DAppProviderService";
}

impl<B> tonic::codegen::Service<http::Request<B>> for FakeService
where
    B: tonic::codegen::Body + Send + 'static,
    B::Error: Into<tonic::codegen::StdError> + Send + 'static,
{
    type Response = http::Response<tonic::body::Body>;
    type Error = Infallible;
    type Future = tonic::codegen::BoxFuture<Self::Response, Infallible>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, req: http::Request<B>) -> Self::Future {
        let mode = self.mode;
        agent_logic::sync::lock(&self.calls).push(req.uri().path().to_string());
        // Every request is read as one empty message, so the unit codec can decode it
        let (parts, _) = req.into_parts();
        let req = http::Request::from_parts(parts, tonic::body::Body::new(String::from("\0\0\0\0\0")));
        Box::pin(async move {
            let mut grpc = tonic::server::Grpc::new(RawCodec);
            let path = req.uri().path();
            let progress = mode == Fake::Progress;
            let (updates, ledger_end) = (path.ends_with("/GetUpdates"), path.ends_with("/GetLedgerEnd"));
            Ok(if updates || path.ends_with("/GetActiveContracts") {
                let head = if progress && updates { vec![CHECKPOINT_50.to_vec()] } else { vec![Vec::new(), Vec::new()] };
                grpc.server_streaming(Streams { mode, head }, req).await
            } else {
                let reply = match mode {
                    _ if progress && ledger_end => LEDGER_END_7.to_vec(),
                    Fake::Balances { balance, available, .. } if path.ends_with("/GetPrepaidTrafficBalance") => {
                        prepaid_balance(balance, available)
                    }
                    Fake::Balances { cc, .. } if path.ends_with("/GetBalances") => cc_balances(cc),
                    Fake::Config(env) if path.ends_with("/GetAgentConfig") => bytes_field(1, env.as_bytes()),
                    _ => Vec::new(),
                };
                grpc.unary(Unary { mode, reply }, req).await
            })
        })
    }
}
