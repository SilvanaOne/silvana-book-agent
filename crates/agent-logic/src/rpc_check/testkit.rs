//! An rpc on this machine that proves itself under test keys, for tests of this and dependent crates.

use std::convert::Infallible;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{Result, anyhow};
use message_signing::PartyPublicKey;
use message_signing::ledger_roots::LedgerRoot;
use message_signing::rpc_proof::{
    ALPN, CHANNEL_BYTES, CompositeKeyPair, EXPORTER_LABEL, MAX_STATEMENT_SECS, ProofBlock, RpcStatement, SignedStatement,
    connection_canonical, new_certificate,
};
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use rustls::{RootCertStore, ServerConfig, SupportedProtocolVersion};
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, mpsc};
use tokio_rustls::TlsAcceptor;
use tonic::service::Routes;
use tonic::transport::{ClientTlsConfig, Endpoint};

use super::{ALPN_H2, CheckSettings, Memory};
use crate::transport::ChannelOpts;
use crate::{clock, supervise, sync};

/// The network of these tests.
pub const NETWORK: &str = "devnet";
/// The name of the root key that a [`World`] knows.
pub const ROOT: &str = "root";
/// The name of the second root key that a [`World`] knows.
pub const SPARE_ROOT: &str = "spare";

const DAY: u64 = 24 * 3600;

tokio::task_local! {
    static CURRENT: CheckSettings;
}

static FOR_THE_REST: Mutex<Option<CheckSettings>> = Mutex::new(None);

pub(super) fn current() -> Option<CheckSettings> {
    CURRENT.try_with(Clone::clone).ok().or_else(|| sync::lock(&FOR_THE_REST).clone())
}

/// Runs `work` as if the process environment said `settings`.
pub async fn with_settings<F: Future>(settings: CheckSettings, work: F) -> F::Output {
    CURRENT.scope(settings, work).await
}

/// As [`with_settings`], for all that runs outside of it in this process: a worker runs in a task
/// of its own, which `with_settings` does not reach.
pub fn use_settings(settings: CheckSettings) {
    *sync::lock(&FOR_THE_REST) = Some(settings);
}

impl CheckSettings {
    /// `ep`, which does the TLS without a check, with the web certificates that the test trusts.
    pub(crate) fn trusting(&self, ep: Endpoint, opts: ChannelOpts) -> Result<Endpoint> {
        let Some(world) = self.world.as_ref().filter(|_| ep.uri().scheme_str() == Some("https")) else {
            return Ok(ep);
        };
        let host = ep.uri().host().unwrap_or_default().trim_matches(['[', ']']).to_owned();
        let tls = ClientTlsConfig::new().trust_anchors(world.authorities.roots.clone());
        Ok(ep.tls_config(tls.domain_name(host).timeout(opts.tls))?)
    }
}

/// What a test trusts and remembers in place of what is built in and of the process's memory.
#[derive(Debug)]
pub struct World {
    pub(super) roots: Vec<LedgerRoot>,
    pub(super) authorities: RootCertStore,
    pub(super) memory: Memory,
}

impl World {
    /// For a test with an rpc of its own: these root keys, and these web certificates.
    pub fn new(roots: Vec<LedgerRoot>, authorities: RootCertStore) -> Arc<Self> {
        Arc::new(Self { roots, authorities, memory: Memory::new() })
    }

    /// Settings in this world, which share its memory. `variables` are the names and values that
    /// the environment would have.
    pub fn settings(self: &Arc<Self>, variables: &[(&str, &str)]) -> Result<CheckSettings> {
        let value = |name: &str| variables.iter().find(|(known, _)| *known == name).map(|(_, value)| value.into());
        Ok(CheckSettings { world: Some(self.clone()), ..CheckSettings::from_lookup(&value)? })
    }
}

fn pair(name: &str) -> Result<CompositeKeyPair> {
    CompositeKeyPair::from_secrets(
        &test_keys::p384::scalar(format!("agent_logic.rpc_check.{name}.p384")),
        &test_keys::mldsa65::seed(format!("agent_logic.rpc_check.{name}.mldsa65")),
    )
}

/// The ledger service's public key `name`, as `LEDGER_SERVICE_PUBLIC_KEY` has it.
pub fn ledger_key(name: &str) -> String {
    let key = test_keys::ed25519::signing_key(format!("agent_logic.rpc_check.{name}"));
    bs58::encode(key.verifying_key().as_bytes()).into_string()
}

fn party_key(text: &str) -> Result<PartyPublicKey> {
    PartyPublicKey::from_bytes(&crate::config::decode_public_key(text)?)
}

/// What a proof says, and who signs it; the keys go by name.
#[derive(Clone, Debug)]
pub struct Proof {
    pub network: String,
    pub domain: String,
    pub root: &'static str,
    pub proof_key: &'static str,
    /// When the certificate begins and ends, and the statement.
    pub certificate: (u64, u64),
    pub statement: (u64, u64),
    /// The key that the statement names, and the one that signs for the connection.
    pub connection_key: &'static str,
    pub signer: &'static str,
    pub ledger_keys: Vec<String>,
}

impl Proof {
    /// A genuine proof of the server `domain` with the ledger key `answers`. Its certificate is the
    /// same one throughout the process.
    pub fn of(domain: &str) -> Self {
        static BEGUN: OnceLock<u64> = OnceLock::new();
        let now = clock::now_secs();
        let begun = BEGUN.get_or_init(|| now.saturating_sub(DAY));
        Self {
            network: NETWORK.into(),
            domain: domain.into(),
            root: ROOT,
            proof_key: "proof",
            certificate: (*begun, begun.saturating_add(DAY.saturating_mul(365))),
            statement: (now, now.saturating_add(MAX_STATEMENT_SECS)),
            connection_key: "rpc",
            signer: "rpc",
            ledger_keys: vec![ledger_key("answers")],
        }
    }

    /// The block for the connection `channel`.
    pub fn block(&self, channel: &[u8; CHANNEL_BYTES]) -> Result<Vec<u8>> {
        let (root, proof_key) = (pair(self.root)?, pair(self.proof_key)?);
        let (from, until) = self.certificate;
        let certificate = new_certificate(
            &self.network,
            root.public().clone(),
            proof_key.public().clone(),
            from,
            until.saturating_sub(from),
        )?;
        let (issued_at, expires_at) = self.statement;
        let statement = RpcStatement {
            network: self.network.clone(),
            domain: self.domain.clone(),
            image: "devnet-202701010000-0000000-00000000".into(),
            connection_key: pair(self.connection_key)?.public().clone(),
            ledger_public_keys: self.ledger_keys.iter().map(|key| party_key(key)).collect::<Result<_>>()?,
            issued_at,
            expires_at,
        }
        .canonical_bytes()?;
        ProofBlock::encode(Some(&ProofBlock {
            connection_signature: pair(self.signer)?.sign(&connection_canonical(channel, &statement))?,
            signed: SignedStatement {
                certificate_signature: root.sign(&certificate)?,
                certificate,
                statement_signature: proof_key.sign(&statement)?,
                statement,
            },
        }))
    }
}

/// Makes the bytes for a connection from its channel binding.
pub type MakeBytes = Arc<dyn Fn(&[u8; CHANNEL_BYTES]) -> Vec<u8> + Send + Sync>;

/// What the server does on a connection whose client speaks the proof's protocol.
#[derive(Clone)]
pub enum Answer {
    Proof(Proof),
    /// These bytes, then HTTP/2.
    Bytes(MakeBytes),
    /// These bytes and then nothing, but the connection stays open.
    Silence(Vec<u8>),
    /// These bytes, and the end of the connection.
    End(Vec<u8>),
}

struct Behaviour {
    answer: Answer,
    tls: Arc<ServerConfig>,
}

/// The server; it ends with this value.
pub struct TestRpc {
    world: Arc<World>,
    address: SocketAddr,
    certificate: CertificateDer<'static>,
    key: Vec<u8>,
    behaviour: Arc<Mutex<Behaviour>>,
    unasked: tokio::sync::Mutex<mpsc::UnboundedReceiver<Vec<u8>>>,
    connections: Arc<AtomicUsize>,
    closing: Arc<Notify>,
    tasks: Vec<tokio::task::AbortHandle>,
}

impl Drop for TestRpc {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

impl TestRpc {
    /// A server at `address` with a web certificate for `localhost`, `127.0.0.1` and `::1`. It proves
    /// itself as `localhost`, and serves `service` after that.
    pub async fn start(address: &str, service: Routes) -> Result<Self> {
        let names = ["localhost", "127.0.0.1", "::1"].map(str::to_owned);
        let made = rcgen::generate_simple_self_signed(names)?;
        Self::with_certificate(address, service, made.cert.der().clone(), made.signing_key.serialize_der()).await
    }

    /// Another server with the web certificate and TLS key of this one, as an attacker who took
    /// them has it.
    pub async fn twin(&self, service: Routes) -> Result<Self> {
        Self::with_certificate("127.0.0.1:0", service, self.certificate.clone(), self.key.clone()).await
    }

    async fn with_certificate(
        address: &str,
        service: Routes,
        certificate: CertificateDer<'static>,
        key: Vec<u8>,
    ) -> Result<Self> {
        let mut authorities = RootCertStore::empty();
        authorities.add(certificate.clone())?;
        let roots = [ROOT, SPARE_ROOT]
            .into_iter()
            .map(|name| Ok(LedgerRoot { network: NETWORK, sha256: pair(name)?.public().root_sha256()? }))
            .collect::<Result<_>>()?;
        let listener = TcpListener::bind(address).await?;
        let address = listener.local_addr()?;
        let behaviour = Arc::new(Mutex::new(Behaviour {
            answer: Answer::Proof(Proof::of("localhost")),
            tls: server_config(&certificate, &key, &[ALPN, ALPN_H2], rustls::ALL_VERSIONS)?,
        }));
        let connections = Arc::<AtomicUsize>::default();
        let (http, incoming) = mpsc::channel(8);
        let (heard, unasked) = mpsc::unbounded_channel();
        let shared = Shared { behaviour, heard, closing: Arc::default(), http };
        let accept = supervise::try_spawn("the test rpc", accept(listener, connections.clone(), shared.clone()));
        let http = supervise::try_spawn("the test rpc's HTTP/2", async move {
            let _ = tonic::transport::Server::builder()
                .add_routes(service)
                .serve_with_incoming(tokio_stream::wrappers::ReceiverStream::new(incoming))
                .await;
        });
        Ok(Self {
            world: World::new(roots, authorities),
            address,
            certificate,
            key,
            behaviour: shared.behaviour,
            unasked: tokio::sync::Mutex::new(unasked),
            connections,
            closing: shared.closing,
            tasks: [accept, http].into_iter().flatten().map(|task| task.abort_handle()).collect(),
        })
    }

    pub fn port(&self) -> u16 {
        self.address.port()
    }

    /// Its address by the name it proves.
    pub fn url(&self) -> String {
        format!("https://localhost:{}", self.port())
    }

    /// Settings that trust this server's certificate and the test roots, and share one memory.
    /// `variables` are the names and values that the environment would have.
    pub fn settings(&self, variables: &[(&str, &str)]) -> Result<CheckSettings> {
        self.world.settings(variables)
    }

    /// As [`settings`](Self::settings), on the network of these tests, without a root key for it.
    pub fn settings_without_roots(&self, variables: &[(&str, &str)]) -> Result<CheckSettings> {
        World::new(Vec::new(), self.world.authorities.clone()).settings(variables)
    }

    pub fn answer(&self, answer: Answer) {
        sync::lock(&self.behaviour).answer = answer;
    }

    /// Lets the server choose only among `protocols`, in these versions of TLS.
    pub fn speak(&self, protocols: &[&[u8]], versions: &[&'static SupportedProtocolVersion]) -> Result<()> {
        let tls = server_config(&self.certificate, &self.key, protocols, versions)?;
        sync::lock(&self.behaviour).tls = tls;
        Ok(())
    }

    /// The server of today: HTTP/2 only.
    pub fn speak_http2_only(&self) -> Result<()> {
        self.speak(&[ALPN_H2], rustls::ALL_VERSIONS)
    }

    /// Connections accepted so far.
    pub fn connections(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }

    /// Waits until a client that got [`Answer::Silence`] is gone: what it sent besides the handshake.
    pub async fn unasked(&self) -> Option<Vec<u8>> {
        self.unasked.lock().await.recv().await
    }

    /// Ends the connections that are open.
    pub fn close_connections(&self) {
        self.closing.notify_waiters();
    }
}

fn server_config(
    certificate: &CertificateDer<'static>,
    key: &[u8],
    protocols: &[&[u8]],
    versions: &[&'static SupportedProtocolVersion],
) -> Result<Arc<ServerConfig>> {
    let mut config = ServerConfig::builder_with_provider(Arc::new(rustls::crypto::aws_lc_rs::default_provider()))
        .with_protocol_versions(versions)?
        .with_no_client_auth()
        .with_single_cert(vec![certificate.clone()], PrivatePkcs8KeyDer::from(key.to_vec()).into())?;
    config.alpn_protocols = protocols.iter().map(|name| name.to_vec()).collect();
    Ok(Arc::new(config))
}

/// What a connection needs of its server.
#[derive(Clone)]
struct Shared {
    behaviour: Arc<Mutex<Behaviour>>,
    heard: mpsc::UnboundedSender<Vec<u8>>,
    closing: Arc<Notify>,
    http: mpsc::Sender<Result<DuplexStream, Infallible>>,
}

async fn accept(listener: TcpListener, connections: Arc<AtomicUsize>, shared: Shared) {
    while let Ok((tcp, _)) = listener.accept().await {
        connections.fetch_add(1, Ordering::SeqCst);
        let shared = shared.clone();
        supervise::try_spawn("a connection of the test rpc", async move { shared.serve(tcp).await.ok() });
    }
}

impl Shared {
    async fn serve(self, tcp: TcpStream) -> Result<()> {
        let closed = self.closing.notified();
        let (answer, tls) = {
            let behaviour = sync::lock(&self.behaviour);
            (behaviour.answer.clone(), behaviour.tls.clone())
        };
        let mut tls = TlsAcceptor::from(tls).accept(tcp).await?;
        let mut first = Vec::new();
        if tls.get_ref().1.alpn_protocol() == Some(ALPN) {
            let channel = tls.get_ref().1.export_keying_material([0; CHANNEL_BYTES], EXPORTER_LABEL, Some(&[]))?;
            first = match answer {
                Answer::Proof(proof) => proof.block(&channel)?,
                Answer::Bytes(make) => make(&channel),
                Answer::Silence(bytes) => {
                    tls.write_all(&bytes).await?;
                    tls.flush().await?;
                    let mut heard = Vec::new();
                    while matches!(tls.read_buf(&mut heard).await, Ok(more) if more > 0) {}
                    return Ok(self.heard.send(heard)?);
                }
                Answer::End(bytes) => {
                    tls.write_all(&bytes).await?;
                    return Ok(tls.shutdown().await?);
                }
            };
        }
        let (mut near, far) = tokio::io::duplex(64 * 1024);
        self.http.send(Ok(far)).await.map_err(|_| anyhow!("the test rpc ended"))?;
        // In one write with the first bytes of HTTP/2, which the client must not lose.
        near.read_buf(&mut first).await?;
        tls.write_all(&first).await?;
        tokio::select! {
            copied = tokio::io::copy_bidirectional(&mut tls, &mut near) => { copied?; }
            () = closed => {}
        }
        Ok(())
    }
}
