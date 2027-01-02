use super::testkit::{Answer, NETWORK, Proof, SPARE_ROOT, TestRpc, World, ledger_key, with_settings};
use super::*;
use crate::test_logs::LogBuf;
use crate::transport::{ChannelOpts, connect_channel, connect_checked};
use std::convert::Infallible;
use tonic::codec::{Codec, DecodeBuf, Decoder, EncodeBuf, Encoder};
use tonic::codegen::http;
use tonic::codegen::http::uri::PathAndQuery;
use tonic::service::Routes;
use tonic::transport::Channel;
use tonic::{Code, Request, Response, Status};

const MODES: [&[(&str, &str)]; 3] = [&[], &[(PROOF_ENV, "required")], &[(PROOF_ENV, "off")]];
const DAY: u64 = 24 * 3600;

/// Codec for empty messages.
#[derive(Clone, Copy, Default)]
struct Unit;

impl Encoder for Unit {
    type Item = ();
    type Error = Status;
    fn encode(&mut self, _: (), _: &mut EncodeBuf<'_>) -> Result<(), Status> {
        Ok(())
    }
}

impl Decoder for Unit {
    type Item = ();
    type Error = Status;
    fn decode(&mut self, _: &mut DecodeBuf<'_>) -> Result<Option<()>, Status> {
        Ok(Some(()))
    }
}

impl Codec for Unit {
    type Encode = ();
    type Decode = ();
    type Encoder = Self;
    type Decoder = Self;
    fn encoder(&mut self) -> Self {
        Self
    }
    fn decoder(&mut self) -> Self {
        Self
    }
}

/// Answers when the request names an `https` address, as today's do.
#[derive(Clone)]
struct Echo;

impl tonic::server::UnaryService<()> for Echo {
    type Response = ();
    type Future = tonic::codegen::BoxFuture<Response<()>, Status>;
    fn call(&mut self, _: Request<()>) -> Self::Future {
        Box::pin(std::future::ready(Ok(Response::new(()))))
    }
}

impl tonic::server::NamedService for Echo {
    const NAME: &'static str = "test.Echo";
}

impl tonic::codegen::Service<http::Request<tonic::body::Body>> for Echo {
    type Response = http::Response<tonic::body::Body>;
    type Error = Infallible;
    type Future = tonic::codegen::BoxFuture<Self::Response, Infallible>;

    fn poll_ready(&mut self, _: &mut TaskContext<'_>) -> Poll<Result<(), Infallible>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: http::Request<tonic::body::Body>) -> Self::Future {
        assert_eq!(request.uri().scheme_str(), Some("https"));
        Box::pin(async move { Ok(tonic::server::Grpc::new(Unit).unary(Echo, request).await) })
    }
}

async fn call(channel: &Channel) -> Result<(), Status> {
    let mut grpc = tonic::client::Grpc::new(channel.clone());
    grpc.ready().await.map_err(|e| Status::from_error(Box::new(e)))?;
    grpc.unary(Request::new(()), PathAndQuery::from_static("/test.Echo/Echo"), Unit).await.map(drop)
}

fn opts() -> ChannelOpts {
    ChannelOpts { request: None, keepalive: false, ..ChannelOpts::default() }
}

async fn start() -> TestRpc {
    TestRpc::start("127.0.0.1:0", Routes::new(Echo)).await.unwrap()
}

fn on_devnet(rpc: &TestRpc, more: &[(&str, &str)]) -> CheckSettings {
    rpc.settings(&[&[(NETWORK_ENV, NETWORK)], more].concat()).unwrap()
}

/// Connects to `url` and makes a call: what the rpc proved, or why there is no connection, as the
/// UNAVAILABLE that the rest of the agent sees.
async fn connect_to(url: &str, opts: ChannelOpts, settings: &CheckSettings) -> Result<Option<Proven>, String> {
    let connecting = tokio::time::timeout(Duration::from_secs(20), connect_checked(url, opts, settings));
    match connecting.await.expect("a connect is bounded") {
        Ok((channel, statement)) => {
            call(&channel).await.unwrap();
            Ok(statement)
        }
        Err(e) => {
            let status = Status::from_error(Box::new(e.downcast::<tonic::transport::Error>().unwrap()));
            assert_eq!(status.code(), Code::Unavailable, "{status}");
            Err(status.message().to_owned())
        }
    }
}

async fn connect(rpc: &TestRpc, settings: &CheckSettings) -> Result<Option<Proven>, String> {
    connect_to(&rpc.url(), opts(), settings).await
}

/// The error of a connect that must fail with `why` in it.
#[track_caller]
fn assert_refused(result: Result<Option<Proven>, String>, why: &str) {
    let error = result.expect_err(why);
    assert!(error.contains(why), "{error:?} does not say {why:?}");
}

fn good() -> Proof {
    Proof::of("localhost")
}

#[tokio::test]
async fn a_genuine_proof_is_accepted_and_tells_the_ledger_keys() {
    let rpc = start().await;
    let key = ledger_key("answers");
    for more in [&[][..], &[(PROOF_ENV, "required")], &[(LEDGER_KEY_ENV, &key)], &[(LEDGER_KEY_ENV, " ")]] {
        let proven = connect(&rpc, &on_devnet(&rpc, more)).await.unwrap().unwrap();
        assert_eq!(proven.statement.domain, "localhost");
        assert_eq!(proven.statement.ledger_public_keys.len(), 1);
    }
    let other = ledger_key("another");
    let settings = on_devnet(&rpc, &[(LEDGER_KEY_ENV, &other)]);
    assert_refused(connect(&rpc, &settings).await, "does not have the public key set in LEDGER_SERVICE_PUBLIC_KEY");

    rpc.answer(Answer::Proof(Proof { root: SPARE_ROOT, ..good() }));
    connect(&rpc, &on_devnet(&rpc, &[])).await.unwrap().unwrap();
}

#[tokio::test]
async fn a_proof_that_does_not_hold_is_refused_whether_or_not_one_is_required() {
    let rpc = start().await;
    let now = clock::now_secs();
    let hour = 3600;
    for (proof, why) in [
        (Proof { signer: "rpc of an earlier start", ..good() }, "the signature of the connection does not hold"),
        (Proof { statement: (now - 2 * hour, now - hour), ..good() }, "the statement ended"),
        (Proof { certificate: (now - 366 * DAY, now - DAY), ..good() }, "the certificate ended"),
        (Proof { network: "testnet".into(), ..good() }, "the proof is for the network testnet"),
        (Proof::of("rpc.example.com"), "the proof is for the server rpc.example.com"),
        (Proof { root: "stranger", ..good() }, "not signed by a known root key"),
    ] {
        rpc.answer(Answer::Proof(proof));
        for more in &MODES[..2] {
            assert_refused(connect(&rpc, &on_devnet(&rpc, more)).await, why);
        }
    }
    for eighth in 0..8 {
        rpc.answer(Answer::Bytes(Arc::new(move |channel| {
            let mut block = good().block(channel).unwrap();
            let at = BLOCK_HEADER_BYTES + (block.len() - BLOCK_HEADER_BYTES) * eighth / 8 + 20;
            block[at] ^= 1;
            block
        })));
        assert_refused(connect(&rpc, &on_devnet(&rpc, &[])).await, "the rpc localhost is refused");
    }
}

/// The block that `rpc` makes for a connection of our own.
async fn block_of(rpc: &TestRpc) -> Vec<u8> {
    let check = on_devnet(rpc, &[]).check(&rpc.url().parse().unwrap()).unwrap().unwrap();
    let tls = TlsConnector::from(check.tls_config().unwrap());
    let tcp = TcpStream::connect(("127.0.0.1", rpc.port())).await.unwrap();
    let mut stream = tls.connect("localhost".try_into().unwrap(), tcp).await.unwrap();
    ProofBlock::encode(read_block(&mut stream).await.unwrap().as_ref()).unwrap()
}

#[tokio::test]
async fn a_relay_with_the_servers_tls_key_cannot_pass_its_proof_on() {
    let genuine = start().await;
    let relay = genuine.twin(Routes::new(Echo)).await.unwrap();
    connect(&relay, &on_devnet(&genuine, &[])).await.unwrap().expect("with the connection key, it would do");
    let block = block_of(&genuine).await;
    relay.answer(Answer::Bytes(Arc::new(move |_| block.clone())));
    let refused = connect(&relay, &on_devnet(&genuine, &[])).await;
    assert_refused(refused, "the signature of the connection does not hold");
}

#[tokio::test]
async fn a_certificate_older_than_one_that_held_is_refused() {
    let rpc = start().await;
    let settings = on_devnet(&rpc, &[]);
    let now = clock::now_secs();
    let newer = Proof { proof_key: "proof 2", certificate: (now - 10, now + DAY), ..good() };

    rpc.answer(Answer::Proof(Proof { signer: "another", ..newer.clone() }));
    connect(&rpc, &settings).await.unwrap_err();
    rpc.answer(Answer::Proof(good()));
    connect(&rpc, &settings).await.unwrap().expect("a certificate counts only once all of its proof held");

    rpc.answer(Answer::Proof(newer));
    connect(&rpc, &settings).await.unwrap().unwrap();
    rpc.answer(Answer::Proof(good()));
    assert_refused(connect(&rpc, &settings).await, "older than one seen before");
}

#[tokio::test]
async fn every_reconnect_is_checked_again() {
    let rpc = start().await;
    let logs = LogBuf::default();
    let _guard = logs.capture(tracing::Level::ERROR);
    let (channel, _) = connect_checked(&rpc.url(), opts(), &on_devnet(&rpc, &[])).await.unwrap();
    call(&channel).await.unwrap();

    rpc.answer(Answer::Proof(Proof { signer: "another", ..good() }));
    rpc.close_connections();
    for _ in 0..2 {
        let refused = until(&channel, |result| matches!(result, Err(e) if e.message().contains("is refused"))).await;
        assert_eq!(refused.unwrap_err().code(), Code::Unavailable);
    }
    assert_eq!(logs.count("is refused"), 1, "the same refusal is logged once");

    rpc.answer(Answer::Proof(good()));
    until(&channel, Result::is_ok).await.unwrap();
    assert!(rpc.connections() >= 4, "{}", rpc.connections());
}

/// Calls until `done`: the channel notices only after a while that its connection is gone.
async fn until(channel: &Channel, done: impl Fn(&Result<(), Status>) -> bool) -> Result<(), Status> {
    for _ in 0..500 {
        let result = call(channel).await;
        if done(&result) {
            return result;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the channel did not reconnect as expected");
}

#[tokio::test]
async fn a_block_is_bounded_in_length_and_time_and_the_client_waits_for_it() {
    let rpc = start().await;
    let settings = on_devnet(&rpc, &[]);
    let too_long = u32::try_from(message_signing::rpc_proof::MAX_BLOCK_BYTES + 1).unwrap().to_be_bytes().to_vec();
    rpc.answer(Answer::Silence(too_long));
    assert_refused(connect(&rpc, &settings).await, "the rpc localhost is refused");
    assert_eq!(rpc.unasked().await.unwrap(), b"");

    let half = {
        let block = good().block(&[0; CHANNEL_BYTES]).unwrap();
        block[..block.len() / 2].to_vec()
    };
    let hasty = ChannelOpts { tls: Duration::from_millis(500), ..opts() };
    for sent in [Vec::new(), half.clone()] {
        rpc.answer(Answer::Silence(sent));
        assert_refused(connect_to(&rpc.url(), hasty, &settings).await, "did not arrive in time");
        assert_eq!(rpc.unasked().await.unwrap(), b"", "nothing is sent before the proof is checked");
    }
    let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("https://localhost:{}", silent.local_addr().unwrap().port());
    assert_refused(connect_to(&url, hasty, &settings).await, "TLS handshake timeout");
    rpc.answer(Answer::End(half));
    assert_refused(connect(&rpc, &settings).await, "its proof is cut off");
    rpc.answer(Answer::End(Vec::new()));
    assert_refused(connect(&rpc, &settings).await, "its proof did not arrive");
}

#[tokio::test]
async fn an_rpc_without_a_proof_is_refused_only_when_one_is_required() {
    for http2_only in [false, true] {
        let rpc = start().await;
        rpc.answer(Answer::Bytes(Arc::new(|_| ProofBlock::encode(None).unwrap())));
        if http2_only {
            rpc.speak_http2_only().unwrap();
        }
        let logs = LogBuf::default();
        let _guard = logs.capture(tracing::Level::INFO);
        for _ in 0..2 {
            assert_eq!(connect(&rpc, &on_devnet(&rpc, &[])).await, Ok(None));
        }
        assert_eq!((logs.count("WARN"), logs.count("gave no proof")), (1, 1), "said once");
        let required = on_devnet(&rpc, &[(PROOF_ENV, "required")]);
        assert_refused(connect(&rpc, &required).await, "gave no proof, and RPC_PROOF=required");
        assert_eq!(connect(&rpc, &on_devnet(&rpc, &[(PROOF_ENV, "off")])).await, Ok(None));
    }
}

#[tokio::test]
async fn nothing_is_asked_when_it_is_off_or_there_is_nothing_to_check_against() {
    let rpc = start().await;
    // An rpc that is asked for its proof fails.
    rpc.answer(Answer::End(Vec::new()));
    let roots = |variables: &[(&str, &str)]| rpc.settings(variables).unwrap();
    let no_roots = |variables: &[(&str, &str)]| rpc.settings_without_roots(variables).unwrap();
    let network = (NETWORK_ENV, NETWORK);
    for (settings, level, text) in [
        (roots(&[network, (PROOF_ENV, "off")]), "WARN", "RPC_PROOF=off"),
        (no_roots(&[network]), "INFO", "no root key of devnet's ledger service"),
        (roots(&[(NETWORK_ENV, "mainnet")]), "INFO", "no root key of mainnet's ledger service"),
        (roots(&[(NETWORK_ENV, "local")]), "INFO", "no root key of local's ledger service"),
        (roots(&[]), "INFO", "the agent's network is not set"),
    ] {
        // As another process, which has said nothing yet.
        let world = World { roots: settings.roots().to_vec(), authorities: settings.authorities(), memory: Memory::new() };
        let settings = CheckSettings { world: Some(Arc::new(world)), ..settings };
        let logs = LogBuf::default();
        let _guard = logs.capture(tracing::Level::INFO);
        for _ in 0..2 {
            assert_eq!(connect(&rpc, &settings).await, Ok(None), "{text}");
        }
        assert_eq!((logs.count(level), logs.count(text)), (1, 1), "{text}");
    }
    for settings in [
        no_roots(&[network, (PROOF_ENV, "required")]),
        roots(&[(NETWORK_ENV, "local"), (PROOF_ENV, "required")]),
        roots(&[(PROOF_ENV, "required")]),
    ] {
        let before = rpc.connections();
        let error = connect_checked(&rpc.url(), opts(), &settings).await.unwrap_err();
        assert!(error.to_string().contains("RPC_PROOF=required, but"), "{error:#}");
        assert_eq!(rpc.connections(), before);
    }
}

#[tokio::test]
async fn a_required_proof_rules_out_http() {
    let rpc = start().await;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let error = connect_checked(&url, opts(), &on_devnet(&rpc, &[(PROOF_ENV, "required")])).await.unwrap_err();
    assert!(error.to_string().contains("not an https:// address"), "{error:#}");
    for mode in [MODES[0], MODES[2]] {
        let (_, proven) = connect_checked(&url, opts(), &on_devnet(&rpc, mode)).await.unwrap();
        assert_eq!(proven, None);
    }
}

#[tokio::test]
async fn a_connection_needs_http2_and_a_proof_needs_tls_1_3() {
    let rpc = start().await;
    rpc.speak(&[ALPN], &[&rustls::version::TLS12]).unwrap();
    assert_refused(connect(&rpc, &on_devnet(&rpc, &[])).await, "its proof needs TLS 1.3");
    rpc.speak(&[], rustls::ALL_VERSIONS).unwrap();
    assert_refused(connect(&rpc, &on_devnet(&rpc, &[])).await, "HTTP/2 was not negotiated");
}

#[tokio::test]
async fn a_server_with_ipv6_only_is_reached() {
    let rpc = TestRpc::start("[::1]:0", Routes::new(Echo)).await.expect("these tests need the address ::1");
    let settings = on_devnet(&rpc, &[(PROOF_ENV, "required")]);
    connect(&rpc, &settings).await.unwrap().unwrap();
    rpc.answer(Answer::Proof(Proof::of("::1")));
    connect_to(&format!("https://[::1]:{}", rpc.port()), opts(), &settings).await.unwrap().unwrap();
}

// A listener that accepts nothing drops what comes once its queue is full; elsewhere than on Linux
// it may refuse, which is no silence.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn an_address_that_does_not_answer_gives_way_to_the_next() {
    let addresses: Vec<_> = tokio::net::lookup_host("localhost:0").await.unwrap().collect();
    let (first, next) = (addresses[0], *addresses.iter().find(|a| a.is_ipv4() != addresses[0].is_ipv4()).unwrap());
    let rpc = TestRpc::start(&next.to_string(), Routes::new(Echo)).await.unwrap();
    let silent = std::net::SocketAddr::new(first.ip(), rpc.port());
    let socket = if silent.is_ipv4() { tokio::net::TcpSocket::new_v4() } else { tokio::net::TcpSocket::new_v6() }.unwrap();
    socket.bind(silent).unwrap();
    let _listener = socket.listen(1).unwrap();
    let mut queue = Vec::new();
    while let Ok(connected) = tokio::time::timeout(Duration::from_millis(300), TcpStream::connect(silent)).await {
        queue.push(connected.unwrap());
        assert!(queue.len() < 100, "the queue does not fill");
    }
    let started = std::time::Instant::now();
    connect(&rpc, &on_devnet(&rpc, &[(PROOF_ENV, "required")])).await.unwrap().unwrap();
    assert!(started.elapsed() < Duration::from_secs(8), "the silent address is not waited for");
}

#[tokio::test]
async fn an_address_without_a_port_means_443() {
    let rpc = start().await;
    let hasty = ChannelOpts { connect: Duration::from_secs(1), tls: Duration::from_secs(1), ..opts() };
    let error = connect_checked("https://127.0.0.1", hasty, &on_devnet(&rpc, &[])).await.unwrap_err();
    let error = format!("{:?}", error.downcast_ref::<tonic::transport::Error>().unwrap());
    assert!(error.contains("127.0.0.1:443"), "{error}");
}

#[tokio::test]
async fn connect_channel_checks_as_the_process_is_set() {
    let rpc = start().await;
    let url = rpc.url();
    call(&with_settings(on_devnet(&rpc, &[]), connect_channel(&url, opts())).await.unwrap()).await.unwrap();
    rpc.answer(Answer::Proof(Proof { signer: "another", ..good() }));
    let error = with_settings(on_devnet(&rpc, &[]), connect_channel(&url, opts())).await.unwrap_err();
    assert!(format!("{error:#}").contains("the rpc localhost is refused"), "{error:#}");
}

#[test]
fn a_mistyped_setting_is_an_error() {
    let read = |name: &'static str, value: &'static str| {
        CheckSettings::from_lookup(&|asked| (asked == name).then(|| value.into())).map(|settings| settings.mode)
    };
    assert_eq!(CheckSettings::from_lookup(&|_| None).unwrap().mode, Mode::WhenGiven);
    assert_eq!(read(PROOF_ENV, "required").unwrap(), Mode::Required);
    assert_eq!(read(PROOF_ENV, "off").unwrap(), Mode::Off);
    for mistyped in ["", " ", "Required", "required ", "on", "true", "0"] {
        let error = read(PROOF_ENV, mistyped).unwrap_err().to_string();
        assert!(error.contains(PROOF_ENV), "{error}");
    }
}

#[tokio::test]
async fn a_ledger_key_that_cannot_be_read_stops_only_a_connection_that_is_checked() {
    let rpc = start().await;
    for unreadable in ["not a key", "1111"] {
        let key = (LEDGER_KEY_ENV, unreadable);
        let before = rpc.connections();
        for mode in &MODES[..2] {
            let settings = on_devnet(&rpc, &[&[key][..], mode].concat());
            let error = connect_checked(&rpc.url(), opts(), &settings).await.unwrap_err();
            assert!(format!("{error:#}").contains(LEDGER_KEY_ENV), "{error:#}");
        }
        assert_eq!(rpc.connections(), before);

        let network = (NETWORK_ENV, NETWORK);
        let off = on_devnet(&rpc, &[key, (PROOF_ENV, "off")]);
        for unchecked in [off, rpc.settings_without_roots(&[network, key]).unwrap(), rpc.settings(&[key]).unwrap()] {
            assert_eq!(connect(&rpc, &unchecked).await, Ok(None));
        }
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let plain = format!("http://{}", listener.local_addr().unwrap());
        let (_, proven) = connect_checked(&plain, opts(), &on_devnet(&rpc, &[key])).await.unwrap();
        assert_eq!(proven, None);
    }
}

#[tokio::test]
async fn a_command_for_any_ledger_takes_no_key_and_the_network_that_its_user_named() {
    let rpc = start().await;
    let other = ledger_key("another");
    let process = rpc.settings(&[(NETWORK_ENV, "mainnet"), (LEDGER_KEY_ENV, &other)]).unwrap();
    let (named, unnamed) = with_settings(process, async {
        (CheckSettings::for_any_ledger(Some(NETWORK)).unwrap(), CheckSettings::for_any_ledger(None).unwrap())
    })
    .await;
    connect(&rpc, &named).await.unwrap().expect("checked for devnet, by no key");
    assert_eq!(connect(&rpc, &unnamed).await, Ok(None), "mainnet has no root key here");
}
