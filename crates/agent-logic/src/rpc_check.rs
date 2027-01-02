//! The check that the orderbook-rpc is the one its ledger service vouches for
//! ([`message_signing::rpc_proof`]).
//!
//! It runs on each connection to an `https` address that [`crate::transport::connect_channel`] makes,
//! reconnects included, before the agent sends anything. `RPC_PROOF` decides:
//!
//! | `RPC_PROOF` | a proof that does not hold | no proof | nothing to check it against, or `http://` |
//! |---|---|---|---|
//! | not set | refused | connected, with a warning | connected |
//! | `required` | refused | refused | refused |
//! | `off` | never asked for | connected | connected |
//!
//! Nothing to check it against: the agent's network is not known, or no root key of its ledger
//! service is built in.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context as TaskContext, Poll};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioIo;
use message_signing::PartyPublicKey;
use message_signing::ledger_roots::{LEDGER_ROOTS, LedgerRoot};
use message_signing::rpc_proof::{
    ALPN, BLOCK_HEADER_BYTES, CHANNEL_BYTES, EXPORTER_LABEL, Expected, ProofBlock, VerifiedStatement, block_length,
    server_name,
};
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ProtocolVersion, RootCertStore};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use tonic::codegen::http::Uri;
use tonic::transport::Endpoint;
use tower::Service;
use tracing::{debug, error, info, warn};

use crate::clock;
use crate::control_store::NETWORK_ENV;
use crate::network::signing_network;
use crate::sync;

#[cfg(any(test, feature = "testkit"))]
#[doc(hidden)]
pub mod testkit;
#[cfg(test)]
mod tests;

/// Whether the rpc must prove itself: `required`, `off`, or not set.
pub const PROOF_ENV: &str = "RPC_PROOF";
/// The ledger service's public key, which the rpc's proof must name when it is set.
pub const LEDGER_KEY_ENV: &str = "LEDGER_SERVICE_PUBLIC_KEY";

const ALPN_H2: &[u8] = b"h2";

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// What the ledger service states about the rpc. Boxed, because its ML-DSA-65 keys would make the
/// futures around it large.
pub type Proven = Box<VerifiedStatement>;

/// Refuses a mistyped `RPC_PROOF`. Programs call it at their start, because a connection that
/// fails for it later looks like an rpc that is down.
///
/// # Errors
/// When the variable is set to anything else than `required` or `off`, also when it is empty.
pub fn check_env() -> Result<()> {
    Mode::parse(std::env::var_os(PROOF_ENV).as_deref()).map(drop)
}

/// What `RPC_PROOF` asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    /// Not set.
    WhenGiven,
    Required,
    Off,
}

impl Mode {
    fn parse(value: Option<&OsStr>) -> Result<Self> {
        match value.map(OsStr::to_str) {
            None => Ok(Self::WhenGiven),
            Some(Some("required")) => Ok(Self::Required),
            Some(Some("off")) => Ok(Self::Off),
            Some(_) => bail!("{PROOF_ENV} is neither \"required\" nor \"off\": correct it, or remove it"),
        }
    }
}

/// What a program remembers of the checks it made.
#[derive(Debug)]
struct Memory {
    /// The start of the newest certificate that held, by network.
    newest: Mutex<BTreeMap<&'static str, u64>>,
    /// The last refusal written to the log, until a proof holds.
    refusal: Mutex<Option<String>>,
    said_off: AtomicBool,
    said_unchecked: AtomicBool,
    said_missing: AtomicBool,
}

static MEMORY: Memory = Memory::new();

impl Memory {
    const fn new() -> Self {
        Self {
            newest: Mutex::new(BTreeMap::new()),
            refusal: Mutex::new(None),
            said_off: AtomicBool::new(false),
            said_unchecked: AtomicBool::new(false),
            said_missing: AtomicBool::new(false),
        }
    }

    fn newest(&self, network: &str) -> u64 {
        sync::lock(&self.newest).get(network).copied().unwrap_or(0)
    }

    fn held(&self, network: &'static str, not_before: u64) {
        let mut newest = sync::lock(&self.newest);
        let known = newest.entry(network).or_default();
        *known = not_before.max(*known);
        *sync::lock(&self.refusal) = None;
    }

    /// Whether `why` is not what was logged last: every worker reconnects again and again.
    fn is_new_refusal(&self, why: &str) -> bool {
        let mut last = sync::lock(&self.refusal);
        let new = last.as_deref() != Some(why);
        if new {
            *last = Some(why.to_owned());
        }
        new
    }
}

/// True the first time only.
fn first(said: &AtomicBool) -> bool {
    !said.swap(true, Ordering::Relaxed)
}

/// How the rpc is checked, as the operator set it.
#[derive(Clone, Debug)]
pub struct CheckSettings {
    mode: Mode,
    /// `AGENT_NETWORK`.
    network: Option<String>,
    /// `LEDGER_SERVICE_PUBLIC_KEY` as it is written. Only a check reads it, so that one that cannot
    /// be read stops no connection that is not checked.
    ledger_key: Option<String>,
    #[cfg(any(test, feature = "testkit"))]
    world: Option<Arc<testkit::World>>,
}

impl CheckSettings {
    /// From `RPC_PROOF`, `AGENT_NETWORK` and `LEDGER_SERVICE_PUBLIC_KEY` of the process.
    ///
    /// # Errors
    /// When `RPC_PROOF` cannot be read.
    pub fn from_env() -> Result<Self> {
        #[cfg(any(test, feature = "testkit"))]
        if let Some(settings) = testkit::current() {
            return Ok(settings);
        }
        Self::from_lookup(&|name| std::env::var_os(name))
    }

    /// Without the `LEDGER_SERVICE_PUBLIC_KEY` of the process, for a command whose rpc need not be
    /// that of the agent in its folder: an onboarding, which compares the key that it is offered
    /// with the rpc's statement, and commands about other parties. `network`, when given, is what
    /// its user chose and takes the place of `AGENT_NETWORK`.
    ///
    /// # Errors
    /// When `RPC_PROOF` cannot be read.
    pub fn for_any_ledger(network: Option<&str>) -> Result<Self> {
        let mut settings = Self::from_env()?;
        settings.ledger_key = None;
        if let Some(network) = network {
            settings.network = Some(network.to_owned());
        }
        Ok(settings)
    }

    /// From the variables that `get` reads.
    ///
    /// # Errors
    /// When `RPC_PROOF` cannot be read.
    pub fn from_lookup(get: &dyn Fn(&str) -> Option<OsString>) -> Result<Self> {
        let text = |name| get(name).map(|value| value.to_string_lossy().trim().to_owned()).filter(|v| !v.is_empty());
        Ok(Self {
            mode: Mode::parse(get(PROOF_ENV).as_deref())?,
            network: text(NETWORK_ENV),
            ledger_key: text(LEDGER_KEY_ENV),
            #[cfg(any(test, feature = "testkit"))]
            world: None,
        })
    }

    pub(crate) fn requires_proof(&self) -> bool {
        self.mode == Mode::Required
    }

    fn roots(&self) -> &[LedgerRoot] {
        #[cfg(any(test, feature = "testkit"))]
        if let Some(world) = &self.world {
            return &world.roots;
        }
        LEDGER_ROOTS
    }

    fn authorities(&self) -> RootCertStore {
        #[cfg(any(test, feature = "testkit"))]
        if let Some(world) = &self.world {
            return world.authorities.clone();
        }
        RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() }
    }

    fn memory(&self) -> &Memory {
        #[cfg(any(test, feature = "testkit"))]
        if let Some(world) = &self.world {
            return &world.memory;
        }
        &MEMORY
    }

    /// The check for connections to `uri`; `None` to connect without one.
    ///
    /// # Errors
    /// With `RPC_PROOF=required`, when the rpc cannot be checked; and when
    /// `LEDGER_SERVICE_PUBLIC_KEY`, which a check needs, cannot be read.
    pub(crate) fn check(&self, uri: &Uri) -> Result<Option<Check>> {
        let required = match self.mode {
            Mode::Off => {
                if first(&self.memory().said_off) {
                    warn!("{PROOF_ENV}=off: this agent does not check that the rpc is the one its ledger service vouches for");
                }
                return Ok(None);
            }
            Mode::Required => true,
            Mode::WhenGiven => false,
        };
        if uri.scheme_str() != Some("https") {
            ensure!(!required, "{PROOF_ENV}=required, but {uri} is not an https:// address, so its rpc cannot prove itself");
            return Ok(None);
        }
        match self.names(uri) {
            Ok((network, domain)) => {
                let ledger_key = self.ledger_key.as_deref().map(crate::config::decode_public_key).transpose();
                let ledger_key = ledger_key
                    .and_then(|key| key.map(|key| PartyPublicKey::from_bytes(&key)).transpose())
                    .with_context(|| format!("{LEDGER_KEY_ENV} cannot be read"))?
                    .map(Box::new);
                Ok(Some(Check { network, domain, required, ledger_key, settings: self.clone() }))
            }
            Err(why) => {
                ensure!(!required, "{PROOF_ENV}=required, but the rpc at {uri} cannot be checked: {why}");
                if first(&self.memory().said_unchecked) {
                    info!("the rpc at {uri} is not checked: {why}");
                }
                Ok(None)
            }
        }
    }

    /// The network and the server name that a proof of the rpc at `uri` must have.
    fn names(&self, uri: &Uri) -> Result<(&'static str, String), String> {
        let network = signing_network(self.network.as_deref(), &uri.to_string())?;
        if !self.roots().iter().any(|root| root.network == network) {
            return Err(format!("this version has no root key of {network}'s ledger service"));
        }
        let domain = server_name(uri.host().unwrap_or_default()).map_err(|e| e.to_string())?;
        Ok((network, domain))
    }
}

/// What the connections to one address are checked against.
#[derive(Debug)]
pub(crate) struct Check {
    network: &'static str,
    domain: String,
    required: bool,
    ledger_key: Option<Box<PartyPublicKey>>,
    settings: CheckSettings,
}

impl Check {
    /// The TLS settings of tonic, and the proof's protocol before HTTP/2.
    fn tls_config(&self) -> Result<Arc<ClientConfig>> {
        let mut config = ClientConfig::builder_with_provider(Arc::new(rustls::crypto::aws_lc_rs::default_provider()))
            .with_safe_default_protocol_versions()
            .context("Failed to configure TLS")?
            .with_root_certificates(self.settings.authorities())
            .with_no_client_auth();
        config.alpn_protocols = vec![ALPN.to_vec(), ALPN_H2.to_vec()];
        Ok(Arc::new(config))
    }

    /// Reads the rpc's proof from a new connection and checks it; `None` when it gave none and
    /// none is required. What follows the proof stays in `tls`.
    async fn run(&self, tls: &mut TlsStream<TcpStream>) -> Result<Option<Proven>, BoxError> {
        let (_, session) = tls.get_ref();
        let block = match session.alpn_protocol() {
            Some(ALPN_H2) => None,
            Some(ALPN) => {
                if session.protocol_version() != Some(ProtocolVersion::TLSv1_3) {
                    return Err(self.refuse("its proof needs TLS 1.3"));
                }
                let channel = session.export_keying_material([0; CHANNEL_BYTES], EXPORTER_LABEL, Some(&[]))?;
                match read_block(tls).await {
                    Ok(block) => block.map(|block| (block, channel)),
                    Err(why) => return Err(self.refuse(why)),
                }
            }
            _ => return Err("HTTP/2 was not negotiated".into()),
        };
        match block {
            Some((block, channel)) => self.verify(&block, &channel).map(Some),
            None if self.required => {
                Err(Box::new(NoProof(self.refusal(format_args!("it gave no proof, and {PROOF_ENV}=required")))))
            }
            None => {
                if first(&self.settings.memory().said_missing) {
                    warn!(
                        "the rpc {} gave no proof that its ledger service vouches for it; {PROOF_ENV}=required refuses such an rpc",
                        self.domain
                    );
                }
                Ok(None)
            }
        }
    }

    fn verify(&self, block: &ProofBlock, channel: &[u8; CHANNEL_BYTES]) -> Result<Proven, BoxError> {
        let memory = self.settings.memory();
        let verified = block
            .verify(
                channel,
                &Expected {
                    network: self.network,
                    domain: &self.domain,
                    roots: self.settings.roots(),
                    ledger_public_key: self.ledger_key.as_deref(),
                    newest_certificate: memory.newest(self.network),
                    now: clock::now_secs(),
                },
            )
            .map(Box::new)
            .map_err(|why| self.refuse(why))?;
        memory.held(self.network, verified.certificate.not_before);
        debug!("the rpc {} proved that it runs the image {}", self.domain, verified.statement.image);
        Ok(verified)
    }

    fn refuse(&self, why: impl std::fmt::Display) -> BoxError {
        self.refusal(why).into()
    }

    fn refusal(&self, why: impl std::fmt::Display) -> String {
        let why = format!("the rpc {} is refused: {why}", self.domain);
        if self.settings.memory().is_new_refusal(&why) {
            error!("{why}");
        }
        why
    }
}

/// The refusal of an rpc that gave no proof although one is required.
#[derive(Debug)]
struct NoProof(String);

impl std::fmt::Display for NoProof {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NoProof {}

/// Whether a connect failed only because the rpc gave no proof. One that has just started has none
/// until its ledger service is connected.
pub(crate) fn is_without_proof(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| cause.is::<NoProof>())
}

/// The block at the start of a connection, and not a byte more; `None` for an empty one.
async fn read_block(from: &mut (impl AsyncRead + Unpin)) -> Result<Option<ProofBlock>, BoxError> {
    let mut header = [0; BLOCK_HEADER_BYTES];
    from.read_exact(&mut header).await.map_err(|e| anyhow!("its proof did not arrive: {e}"))?;
    let mut body = vec![0; block_length(header)?];
    from.read_exact(&mut body).await.map_err(|e| anyhow!("its proof is cut off: {e}"))?;
    Ok(ProofBlock::decode(&body)?)
}

/// Makes checked connections: TCP as tonic does it, TLS, and the proof.
pub(crate) struct Connector {
    http: HttpConnector,
    peer: Arc<Peer>,
}

struct Peer {
    uri: Uri,
    name: ServerName<'static>,
    tls: TlsConnector,
    check: Check,
    /// Bound on finding the address and the TCP connection.
    connect: Duration,
    /// Bound on the TLS handshake and the proof together.
    secure: Duration,
    first_statement: FirstStatement,
}

/// What the first proof that held says, once a connection is open.
pub(crate) type FirstStatement = Arc<OnceLock<Proven>>;

impl Connector {
    /// A connector to the address of `endpoint` with its TCP settings.
    ///
    /// # Errors
    /// When the host is no name for TLS.
    pub(crate) fn new(endpoint: &Endpoint, connect: Duration, tls: Duration, check: Check) -> Result<(Self, FirstStatement)> {
        let uri = endpoint.uri().clone();
        let host = uri.host().unwrap_or_default().trim_start_matches('[').trim_end_matches(']');
        let name = ServerName::try_from(host.to_owned()).context("Failed to configure TLS")?;
        // As tonic's own connector
        let mut http = HttpConnector::new();
        http.enforce_http(false);
        http.set_nodelay(endpoint.get_tcp_nodelay());
        http.set_keepalive(endpoint.get_tcp_keepalive());
        http.set_keepalive_interval(endpoint.get_tcp_keepalive_interval());
        http.set_keepalive_retries(endpoint.get_tcp_keepalive_retries());
        http.set_connect_timeout(Some(connect));
        let first_statement = FirstStatement::default();
        let peer = Arc::new(Peer {
            uri,
            name,
            tls: TlsConnector::from(check.tls_config()?),
            check,
            connect,
            secure: tls,
            first_statement: first_statement.clone(),
        });
        Ok((Self { http, peer }, first_statement))
    }
}

impl Peer {
    async fn secure(&self, tcp: TcpStream) -> Result<TlsStream<TcpStream>, BoxError> {
        let deadline = clock::deadline_after(self.secure);
        let mut tls = tokio::time::timeout_at(deadline, self.tls.connect(self.name.clone(), tcp))
            .await
            .map_err(|_| "TLS handshake timeout")??;
        let proof = tokio::time::timeout_at(deadline, self.check.run(&mut tls))
            .await
            .map_err(|_| self.check.refuse("its proof did not arrive in time"))??;
        if let Some(statement) = proof {
            let _ = self.first_statement.set(statement);
        }
        Ok(tls)
    }
}

impl Service<Uri> for Connector {
    type Response = TokioIo<TlsStream<TcpStream>>;
    type Error = BoxError;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut TaskContext<'_>) -> Poll<Result<(), Self::Error>> {
        self.http.poll_ready(cx).map_err(Into::into)
    }

    /// Connects to the address the connector was made for; tonic gives one with another scheme.
    fn call(&mut self, _: Uri) -> Self::Future {
        let tcp = self.http.call(self.peer.uri.clone());
        let peer = self.peer.clone();
        Box::pin(async move {
            let tcp = tokio::time::timeout(peer.connect, tcp).await.map_err(|_| "TCP connect timeout")??;
            Ok(TokioIo::new(peer.secure(tcp.into_inner()).await?))
        })
    }
}
