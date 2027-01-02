//! Proof that an orderbook-rpc is the one its ledger service vouches for.
//!
//! Clients cannot check the document that AWS signs for the server's image, because it names the
//! connection of the ledger service. So the ledger service, which checked it, vouches for the server:
//!
//! 1. A **root** key, whose hash clients have built in ([`crate::ledger_roots`]), signs a
//!    [`ProofCertificate`] for the ledger service's proof key.
//! 2. The **proof key** signs an [`RpcStatement`] of at most an hour: this connection key speaks for
//!    the server `domain`, which runs the image `image`.
//! 3. The server keeps its **connection key** in memory only and signs the exporter of each client's
//!    TLS connection ([`connection_canonical`]). Both ends compute the exporter (RFC 9266) and no
//!    other connection has it, so a proof cannot be passed on.
//!
//! Every key is a pair, P-384 and ML-DSA-65, and a signature counts only when both halves hold.
//!
//! On the wire the proof is one block, sent by the server as its first bytes on a connection whose
//! ALPN protocol is [`ALPN`]; HTTP/2 follows. Without a valid statement the block is empty.

use std::fmt;

use anyhow::{Result, anyhow, ensure};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use fips204::ml_dsa_65;
use fips204::traits::{KeyGen as _, Signer as _};
use p384::ecdsa::signature::Signer as _;
use p384::pkcs8::EncodePublicKey as _;
use sha2::{Digest, Sha256};
use zeroize::{Zeroize, Zeroizing};

use crate::ledger_roots::LedgerRoot;
use crate::{
    MULTIHASH_SHA256_PREFIX, PartyKeySpec, PartyPublicKey, compute_decentralized_namespace,
    encode_composite_p384_mldsa65_signature, verify_composite_p384_mldsa65_canonical,
};

/// The ALPN protocol of a connection that starts with the server's proof. HTTP/2 follows the block.
pub const ALPN: &[u8] = b"silvana-rpc-proof/1";
/// The exporter of RFC 9266, `tls-exporter`, with an empty context.
pub const EXPORTER_LABEL: &[u8] = b"EXPORTER-Channel-Binding";
/// Length of a connection's exporter.
pub const CHANNEL_BYTES: usize = 32;
/// The block's length comes first, in so many bytes, most significant first.
pub const BLOCK_HEADER_BYTES: usize = 4;
/// A longer block is refused before it is read. A proof has about 17 kB.
pub const MAX_BLOCK_BYTES: usize = 32 * 1024;
/// The longest a statement may be valid.
pub const MAX_STATEMENT_SECS: u64 = 3600;
/// The longest a certificate may be valid.
pub const MAX_CERTIFICATE_SECS: u64 = 400 * 24 * 3600;
/// The clocks of the two sides may differ by this much.
pub const CLOCK_SKEW_SECS: u64 = 300;
/// The environment variable with the ledger service's proof key and its certificate.
pub const LEDGER_PROOF_VAR: &str = "LEDGER_PROOF";

const CERTIFICATE_SCHEME: &str = "silvana.ledger-proof-cert.v1";
const STATEMENT_SCHEME: &str = "silvana.rpc-statement.v1";
const CONNECTION_SCHEME: &str = "silvana.rpc-connection.v1";
/// A certificate has about 5.8 kB, a statement about 3 kB.
const MAX_TEXT_BYTES: usize = 8192;
const MAX_LEDGER_KEYS: usize = 4;
const MAX_IMAGE_ID: usize = 96;
const MAX_DOMAIN: usize = 253;

const LINE_PREFIX: &str = "LP1.";
const SCALAR_BYTES: usize = 48;
const SEED_BYTES: usize = 32;
const LINE_CHECKSUM_BYTES: usize = 8;

/// Why a proof does not hold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProofError {
    /// It cannot be read.
    Format(String),
    /// No built-in root of this network has signed the certificate.
    UnknownRoot,
    /// It is for another network.
    Network(String),
    /// It is for another server.
    Domain(String),
    /// A signature, of what the text names, does not hold.
    Signature(&'static str),
    /// Of the certificate or the statement: valid only from this time on.
    TooEarly(&'static str, u64),
    /// Of the certificate or the statement: it ended at this time.
    Ended(&'static str, u64),
    /// A newer certificate of the ledger service was seen before.
    Superseded,
    /// The ledger service has another key than the one this client knows.
    LedgerKey,
}

impl fmt::Display for ProofError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Format(why) => write!(f, "the proof cannot be read: {why}"),
            Self::UnknownRoot => f.write_str("the ledger service's certificate is not signed by a known root key"),
            Self::Network(other) => write!(f, "the proof is for the network {other}"),
            Self::Domain(other) => write!(f, "the proof is for the server {other}"),
            Self::Signature(of) => write!(f, "the signature of the {of} does not hold"),
            Self::TooEarly(what, from) => write!(f, "the {what} is valid only from {from} on (seconds since 1970); check this machine's clock"),
            Self::Ended(what, at) => write!(f, "the {what} ended at {at} (seconds since 1970)"),
            Self::Superseded => f.write_str("the ledger service's certificate is older than one seen before"),
            Self::LedgerKey => f.write_str("the ledger service does not have the public key set in LEDGER_SERVICE_PUBLIC_KEY"),
        }
    }
}

impl std::error::Error for ProofError {}

fn format_error(why: impl fmt::Display) -> ProofError {
    ProofError::Format(why.to_string())
}

/// A pair of public keys, P-384 and ML-DSA-65.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompositePublicKey {
    p384: PartyPublicKey,
    mldsa65: PartyPublicKey,
}

impl CompositePublicKey {
    /// # Errors
    /// When one of them is of another kind.
    pub fn new(p384: PartyPublicKey, mldsa65: PartyPublicKey) -> Result<Self> {
        ensure!(p384.key_spec() == PartyKeySpec::EcP384, "the first key is not P-384");
        ensure!(mldsa65.key_spec() == PartyKeySpec::MlDsa65, "the second key is not ML-DSA-65");
        Ok(Self { p384, mldsa65 })
    }

    /// From both keys as SPKI DER.
    ///
    /// # Errors
    /// When one is not a valid key of its kind.
    pub fn from_spki(p384: &[u8], mldsa65: &[u8]) -> Result<Self> {
        Self::new(PartyPublicKey::from_bytes(p384)?, PartyPublicKey::from_ml_dsa_65_spki(mldsa65)?)
    }

    pub fn p384(&self) -> &PartyPublicKey {
        &self.p384
    }

    pub fn mldsa65(&self) -> &PartyPublicKey {
        &self.mldsa65
    }

    /// What names the pair in [`crate::ledger_roots`]: the SHA-256 in the namespace that the two keys
    /// own together, which `cloud-agent airgap init-root` prints after `1220`.
    ///
    /// # Errors
    /// None for a valid pair.
    pub fn root_sha256(&self) -> Result<[u8; 32]> {
        let namespace = compute_decentralized_namespace(&[
            &self.p384.canton_fingerprint(),
            &self.mldsa65.canton_fingerprint(),
        ])?;
        let digits = namespace
            .strip_prefix(MULTIHASH_SHA256_PREFIX)
            .ok_or_else(|| anyhow!("unexpected namespace"))?;
        let mut hash = [0; 32];
        hex::decode_to_slice(digits, &mut hash).map_err(|e| anyhow!("unexpected namespace: {e}"))?;
        Ok(hash)
    }

    fn verify(&self, what: &'static str, canonical: &[u8], signature: &[u8]) -> Result<(), ProofError> {
        verify_composite_p384_mldsa65_canonical(&self.p384, &self.mldsa65, canonical, signature)
            .map_err(|_| ProofError::Signature(what))
    }
}

/// What both halves of a pair sign for `canonical`.
pub fn signing_hash(canonical: &[u8]) -> [u8; 32] {
    Sha256::digest(canonical).into()
}

/// A pair of private keys, P-384 and ML-DSA-65, wiped from memory when dropped.
pub struct CompositeKeyPair {
    p384: p384::ecdsa::SigningKey,
    mldsa65: Box<ml_dsa_65::PrivateKey>,
    public: CompositePublicKey,
}

impl fmt::Debug for CompositeKeyPair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CompositeKeyPair(..)")
    }
}

impl CompositeKeyPair {
    /// From 48 and 32 random bytes of the operating system.
    ///
    /// # Errors
    /// When the 48 bytes are no P-384 scalar, which random ones practically never are not.
    pub fn from_secrets(scalar: &[u8; SCALAR_BYTES], seed: &[u8; SEED_BYTES]) -> Result<Self> {
        let p384 = p384::ecdsa::SigningKey::from_slice(scalar).map_err(|_| anyhow!("not a P-384 private key"))?;
        let spki = p384
            .verifying_key()
            .to_public_key_der()
            .map_err(|e| anyhow!("failed to encode the P-384 public key: {e}"))?;
        let (mldsa65_public, mldsa65) = ml_dsa_65::KG::keygen_from_seed(seed);
        let public = CompositePublicKey::new(
            PartyPublicKey::from_bytes(spki.as_bytes())?,
            PartyPublicKey::from_ml_dsa_65_raw(&fips204::traits::SerDes::into_bytes(mldsa65_public))?,
        )?;
        Ok(Self { p384, mldsa65: Box::new(mldsa65), public })
    }

    pub fn public(&self) -> &CompositePublicKey {
        &self.public
    }

    /// The framed signature of both halves over [`signing_hash`].
    ///
    /// # Errors
    /// When the system gives no random bytes.
    pub fn sign(&self, canonical: &[u8]) -> Result<Vec<u8>> {
        let hash = signing_hash(canonical);
        let p384: p384::ecdsa::DerSignature =
            self.p384.try_sign(&hash).map_err(|e| anyhow!("P-384 signing failed: {e}"))?;
        let mldsa65 = self
            .mldsa65
            .try_sign(&hash, &[])
            .map_err(|e| anyhow!("ML-DSA-65 signing failed: {e}"))?;
        encode_composite_p384_mldsa65_signature(p384.as_bytes(), &mldsa65)
    }
}

/// The networks a proof can be for.
fn check_network(network: &str) -> Result<()> {
    ensure!(matches!(network, "devnet" | "testnet" | "mainnet"), "unknown network {network:?}");
    Ok(())
}

/// A server's name as a statement has it: the host of its URL in lowercase, without a port, a final
/// dot or the brackets of an IPv6 address.
///
/// # Errors
/// When it is neither a host name nor an address.
pub fn server_name(host: &str) -> Result<String> {
    let host = host.trim();
    let host = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')).unwrap_or(host);
    let host = host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase();
    check_domain(&host)?;
    Ok(host)
}

fn check_domain(domain: &str) -> Result<()> {
    let allowed = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'-' | b':');
    ensure!(
        !domain.is_empty() && domain.len() <= MAX_DOMAIN && domain.bytes().all(allowed) && !domain.ends_with('.'),
        "not a server name"
    );
    Ok(())
}

fn check_image(image: &str) -> Result<()> {
    let allowed = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-';
    ensure!(
        !image.is_empty() && image.len() <= MAX_IMAGE_ID && image.bytes().all(allowed),
        "not an image id"
    );
    Ok(())
}

/// Reads `key=value` lines in a fixed order.
struct Lines<'a>(std::str::Split<'a, char>);

impl<'a> Lines<'a> {
    fn of(bytes: &'a [u8], scheme: &str) -> Result<Self> {
        ensure!(!bytes.is_empty() && bytes.len() <= MAX_TEXT_BYTES, "{} bytes", bytes.len());
        let text = std::str::from_utf8(bytes).map_err(|_| anyhow!("not text"))?;
        let mut lines = Self(text.split('\n'));
        let found = lines.value("scheme")?;
        ensure!(found == scheme, "not {scheme}");
        Ok(lines)
    }

    fn value(&mut self, key: &str) -> Result<&'a str> {
        self.0
            .next()
            .and_then(|line| line.strip_prefix(key))
            .and_then(|rest| rest.strip_prefix('='))
            .ok_or_else(|| anyhow!("no {key}"))
    }

    fn number(&mut self, key: &str) -> Result<u64> {
        self.value(key)?.parse().map_err(|_| anyhow!("{key} is no number"))
    }

    fn pair(&mut self, p384: &str, mldsa65: &str) -> Result<CompositePublicKey> {
        let p384 = PartyPublicKey::from_base64url(self.value(p384)?)?;
        let mldsa65 = PartyPublicKey::from_base64url(self.value(mldsa65)?)?;
        CompositePublicKey::new(p384, mldsa65)
    }
}

/// A root's certificate for the proof key of a network's ledger service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProofCertificate {
    pub network: String,
    pub root: CompositePublicKey,
    pub proof_key: CompositePublicKey,
    /// Seconds since 1970. Of two certificates the one that starts later is the newer one.
    pub not_before: u64,
    pub not_after: u64,
}

impl ProofCertificate {
    /// The text that the root signs.
    ///
    /// # Errors
    /// When a field is not valid.
    pub fn canonical_bytes(&self) -> Result<Vec<u8>> {
        check_network(&self.network)?;
        let length = self.not_after.saturating_sub(self.not_before);
        ensure!((1..=MAX_CERTIFICATE_SECS).contains(&length), "a certificate is valid for 1 second to 400 days");
        ensure!(self.root != self.proof_key, "the root certifies itself");
        Ok(format!(
            "scheme={CERTIFICATE_SCHEME}\nnetwork={}\nroot_p384_public_key={}\nroot_mldsa65_public_key={}\nproof_p384_public_key={}\nproof_mldsa65_public_key={}\nnot_before={}\nnot_after={}",
            self.network,
            self.root.p384.to_base64url(),
            self.root.mldsa65.to_base64url(),
            self.proof_key.p384.to_base64url(),
            self.proof_key.mldsa65.to_base64url(),
            self.not_before,
            self.not_after,
        )
        .into_bytes())
    }

    /// Reads the text; any other spelling of the same content is refused.
    ///
    /// # Errors
    /// When it is not a certificate.
    pub fn parse_canonical(bytes: &[u8]) -> Result<Self> {
        let mut lines = Lines::of(bytes, CERTIFICATE_SCHEME)?;
        let certificate = Self {
            network: lines.value("network")?.to_owned(),
            root: lines.pair("root_p384_public_key", "root_mldsa65_public_key")?,
            proof_key: lines.pair("proof_p384_public_key", "proof_mldsa65_public_key")?,
            not_before: lines.number("not_before")?,
            not_after: lines.number("not_after")?,
        };
        ensure!(certificate.canonical_bytes()? == bytes, "not in its one valid form");
        Ok(certificate)
    }
}

/// The ledger service's word for a server's connection key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RpcStatement {
    pub network: String,
    /// [`server_name`] of the host that the ledger service itself is connected to.
    pub domain: String,
    /// The image that the server proved on that connection.
    pub image: String,
    pub connection_key: CompositePublicKey,
    /// The keys that the ledger service signs its answers with, usually one.
    pub ledger_public_keys: Vec<PartyPublicKey>,
    /// Seconds since 1970.
    pub issued_at: u64,
    pub expires_at: u64,
}

impl RpcStatement {
    /// The text that the proof key signs.
    ///
    /// # Errors
    /// When a field is not valid.
    pub fn canonical_bytes(&self) -> Result<Vec<u8>> {
        check_network(&self.network)?;
        check_domain(&self.domain)?;
        check_image(&self.image)?;
        let length = self.expires_at.saturating_sub(self.issued_at);
        ensure!((1..=MAX_STATEMENT_SECS).contains(&length), "a statement is valid for 1 second to 1 hour");
        ensure!(
            (1..=MAX_LEDGER_KEYS).contains(&self.ledger_public_keys.len()),
            "a statement names 1 to {MAX_LEDGER_KEYS} keys of the ledger service"
        );
        let keys: Vec<String> = self.ledger_public_keys.iter().map(PartyPublicKey::to_base64url).collect();
        Ok(format!(
            "scheme={STATEMENT_SCHEME}\nnetwork={}\ndomain={}\nimage={}\nconnection_p384_public_key={}\nconnection_mldsa65_public_key={}\nledger_public_keys={}\nissued_at={}\nexpires_at={}",
            self.network,
            self.domain,
            self.image,
            self.connection_key.p384.to_base64url(),
            self.connection_key.mldsa65.to_base64url(),
            keys.join(","),
            self.issued_at,
            self.expires_at,
        )
        .into_bytes())
    }

    /// Reads the text; any other spelling of the same content is refused.
    ///
    /// # Errors
    /// When it is not a statement.
    pub fn parse_canonical(bytes: &[u8]) -> Result<Self> {
        let mut lines = Lines::of(bytes, STATEMENT_SCHEME)?;
        let statement = Self {
            network: lines.value("network")?.to_owned(),
            domain: lines.value("domain")?.to_owned(),
            image: lines.value("image")?.to_owned(),
            connection_key: lines.pair("connection_p384_public_key", "connection_mldsa65_public_key")?,
            ledger_public_keys: lines
                .value("ledger_public_keys")?
                .split(',')
                .map(PartyPublicKey::from_base64url)
                .collect::<Result<_>>()?,
            issued_at: lines.number("issued_at")?,
            expires_at: lines.number("expires_at")?,
        };
        ensure!(statement.canonical_bytes()? == bytes, "not in its one valid form");
        Ok(statement)
    }
}

/// What the server signs for one client connection: its exporter, under the statement it goes with.
pub fn connection_canonical(channel: &[u8; CHANNEL_BYTES], statement: &[u8]) -> Vec<u8> {
    format!(
        "scheme={CONNECTION_SCHEME}\nchannel={}\nstatement_sha256={}",
        hex::encode(channel),
        hex::encode(Sha256::digest(statement)),
    )
    .into_bytes()
}

/// A certificate and a statement with their signatures, as the ledger service gives them.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SignedStatement {
    pub certificate: Vec<u8>,
    pub certificate_signature: Vec<u8>,
    pub statement: Vec<u8>,
    pub statement_signature: Vec<u8>,
}

/// What a client expects of a server.
#[derive(Debug, Clone, Copy)]
pub struct Expected<'a> {
    /// The client's own choice, never what the server said.
    pub network: &'a str,
    /// [`server_name`] of the host the client connected to.
    pub domain: &'a str,
    /// [`crate::ledger_roots::LEDGER_ROOTS`], in tests others.
    pub roots: &'a [LedgerRoot],
    /// The ledger service's key that the client is set up with, if any.
    pub ledger_public_key: Option<&'a PartyPublicKey>,
    /// [`ProofCertificate::not_before`] of the newest certificate seen so far, or 0.
    pub newest_certificate: u64,
    /// Seconds since 1970.
    pub now: u64,
}

/// A certificate and a statement that hold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedStatement {
    pub certificate: ProofCertificate,
    pub statement: RpcStatement,
}

fn check_times(what: &'static str, from: u64, until: u64, now: u64) -> Result<(), ProofError> {
    if now.saturating_add(CLOCK_SKEW_SECS) < from {
        return Err(ProofError::TooEarly(what, from));
    }
    if now > until.saturating_add(CLOCK_SKEW_SECS) {
        return Err(ProofError::Ended(what, until));
    }
    Ok(())
}

/// A certificate that a root of `network` in `roots` has signed. Its times are not checked.
fn verify_certificate(
    bytes: &[u8],
    signature: &[u8],
    network: &str,
    roots: &[LedgerRoot],
) -> Result<ProofCertificate, ProofError> {
    let certificate =
        ProofCertificate::parse_canonical(bytes).map_err(|e| format_error(format_args!("its certificate: {e}")))?;
    if certificate.network != network {
        return Err(ProofError::Network(certificate.network));
    }
    let root = certificate.root.root_sha256().map_err(format_error)?;
    if !roots.iter().any(|known| known.network == network && known.sha256 == root) {
        return Err(ProofError::UnknownRoot);
    }
    certificate.root.verify("certificate", bytes, signature)?;
    Ok(certificate)
}

impl SignedStatement {
    /// Checks the certificate and the statement against `expected`.
    ///
    /// # Errors
    /// With what does not hold.
    pub fn verify(&self, expected: &Expected<'_>) -> Result<VerifiedStatement, ProofError> {
        let certificate =
            verify_certificate(&self.certificate, &self.certificate_signature, expected.network, expected.roots)?;
        check_times("certificate", certificate.not_before, certificate.not_after, expected.now)?;
        if certificate.not_before < expected.newest_certificate {
            return Err(ProofError::Superseded);
        }

        let statement = RpcStatement::parse_canonical(&self.statement)
            .map_err(|e| format_error(format_args!("its statement: {e}")))?;
        certificate.proof_key.verify("statement", &self.statement, &self.statement_signature)?;
        if statement.network != expected.network {
            return Err(ProofError::Network(statement.network));
        }
        if statement.domain != expected.domain {
            return Err(ProofError::Domain(statement.domain));
        }
        check_times("statement", statement.issued_at, statement.expires_at, expected.now)?;
        if let Some(key) = expected.ledger_public_key
            && !statement.ledger_public_keys.contains(key)
        {
            return Err(ProofError::LedgerKey);
        }
        Ok(VerifiedStatement { certificate, statement })
    }
}

/// A server's proof on one connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProofBlock {
    pub signed: SignedStatement,
    /// The connection key's, over [`connection_canonical`].
    pub connection_signature: Vec<u8>,
}

/// The length of the block that `header` announces.
///
/// # Errors
/// When it is longer than any proof.
pub fn block_length(header: [u8; BLOCK_HEADER_BYTES]) -> Result<usize, ProofError> {
    usize::try_from(u32::from_be_bytes(header))
        .ok()
        .filter(|length| *length <= MAX_BLOCK_BYTES)
        .ok_or_else(|| format_error("it is too long"))
}

impl ProofBlock {
    /// The bytes to send, with their header; for `None`, those of an empty block.
    ///
    /// # Errors
    /// When a part is longer than any valid one.
    pub fn encode(block: Option<&Self>) -> Result<Vec<u8>> {
        let mut body = Vec::new();
        if let Some(block) = block {
            for part in [
                &block.signed.certificate,
                &block.signed.certificate_signature,
                &block.signed.statement,
                &block.signed.statement_signature,
                &block.connection_signature,
            ] {
                let length = u16::try_from(part.len()).map_err(|_| anyhow!("a part of the proof is too long"))?;
                body.extend_from_slice(&length.to_be_bytes());
                body.extend_from_slice(part);
            }
        }
        ensure!(body.len() <= MAX_BLOCK_BYTES, "the proof is too long");
        let length = u32::try_from(body.len()).map_err(|_| anyhow!("the proof is too long"))?;
        let mut out = length.to_be_bytes().to_vec();
        out.append(&mut body);
        Ok(out)
    }

    /// Reads what follows the header; `None` for an empty block.
    ///
    /// # Errors
    /// When it is not five parts with their lengths.
    pub fn decode(body: &[u8]) -> Result<Option<Self>, ProofError> {
        if body.is_empty() {
            return Ok(None);
        }
        let mut rest = body;
        let mut part = || -> Result<Vec<u8>, ProofError> {
            let cut = || format_error("it is cut off");
            let (length, after) = rest.split_first_chunk::<2>().ok_or_else(cut)?;
            let (part, after) = after.split_at_checked(usize::from(u16::from_be_bytes(*length))).ok_or_else(cut)?;
            rest = after;
            Ok(part.to_vec())
        };
        let block = Self {
            signed: SignedStatement {
                certificate: part()?,
                certificate_signature: part()?,
                statement: part()?,
                statement_signature: part()?,
            },
            connection_signature: part()?,
        };
        if !rest.is_empty() {
            return Err(format_error("more follows it"));
        }
        Ok(Some(block))
    }

    /// Checks the whole chain for the connection with the exporter `channel`.
    ///
    /// # Errors
    /// With what does not hold.
    pub fn verify(
        &self,
        channel: &[u8; CHANNEL_BYTES],
        expected: &Expected<'_>,
    ) -> Result<VerifiedStatement, ProofError> {
        let verified = self.signed.verify(expected)?;
        verified.statement.connection_key.verify(
            "connection",
            &connection_canonical(channel, &self.signed.statement),
            &self.connection_signature,
        )?;
        Ok(verified)
    }
}

/// The ledger service's proof key with its certificate: the value of [`LEDGER_PROOF_VAR`].
pub struct LedgerProof {
    key: CompositeKeyPair,
    certificate: ProofCertificate,
    certificate_bytes: Vec<u8>,
    certificate_signature: Vec<u8>,
}

impl fmt::Debug for LedgerProof {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LedgerProof")
            .field("network", &self.certificate.network)
            .field("not_before", &self.certificate.not_before)
            .field("not_after", &self.certificate.not_after)
            .finish_non_exhaustive()
    }
}

fn checksum(content: &[u8]) -> [u8; LINE_CHECKSUM_BYTES] {
    let mut sum = [0; LINE_CHECKSUM_BYTES];
    for (to, from) in sum.iter_mut().zip(Sha256::digest(content)) {
        *to = from;
    }
    sum
}

impl LedgerProof {
    /// The value for a new key, from its two secrets, its certificate and the root's signature.
    ///
    /// # Errors
    /// When they do not belong together.
    pub fn encode(
        scalar: &[u8; SCALAR_BYTES],
        seed: &[u8; SEED_BYTES],
        certificate: &[u8],
        certificate_signature: &[u8],
    ) -> Result<Zeroizing<String>> {
        let parsed = ProofCertificate::parse_canonical(certificate)?;
        ensure!(
            *CompositeKeyPair::from_secrets(scalar, seed)?.public() == parsed.proof_key,
            "the certificate is for another key"
        );
        parsed
            .root
            .verify("certificate", certificate, certificate_signature)
            .map_err(|e| anyhow!("{e}"))?;
        let length = u16::try_from(certificate.len()).map_err(|_| anyhow!("the certificate is too long"))?;
        // Large enough from the start: a buffer that grows leaves copies of the key behind.
        let mut content = Zeroizing::new(Vec::with_capacity(MAX_TEXT_BYTES.saturating_mul(2)));
        content.extend_from_slice(scalar);
        content.extend_from_slice(seed);
        content.extend_from_slice(&length.to_be_bytes());
        content.extend_from_slice(certificate);
        content.extend_from_slice(certificate_signature);
        let sum = checksum(&content);
        content.extend_from_slice(&sum);
        let mut line = Zeroizing::new(String::with_capacity(content.len().saturating_mul(2)));
        line.push_str(LINE_PREFIX);
        URL_SAFE_NO_PAD.encode_string(content.as_slice(), &mut line);
        Ok(line)
    }

    /// Reads the value, checks that nothing is missing in it, that key and certificate belong
    /// together, and that a root of `network` in `roots` signed the certificate. A certificate that
    /// has ended, or not begun, is read as well: see [`statement`](Self::statement).
    ///
    /// # Errors
    /// When one of this does not hold. The text never quotes the value.
    pub fn parse(value: &str, network: &str, roots: &[LedgerRoot]) -> Result<Self> {
        let damaged = || anyhow!("{LEDGER_PROOF_VAR} is damaged or cut off: make a new one with cloud-agent airgap ledger-key");
        let encoded = value.trim().strip_prefix(LINE_PREFIX).ok_or_else(damaged)?;
        let content = Zeroizing::new(URL_SAFE_NO_PAD.decode(encoded).map_err(|_| damaged())?);
        let (content, sum) = content.split_last_chunk::<LINE_CHECKSUM_BYTES>().ok_or_else(damaged)?;
        ensure!(checksum(content) == *sum, damaged());
        let (scalar, rest) = content.split_first_chunk::<SCALAR_BYTES>().ok_or_else(damaged)?;
        let (seed, rest) = rest.split_first_chunk::<SEED_BYTES>().ok_or_else(damaged)?;
        let (length, rest) = rest.split_first_chunk::<2>().ok_or_else(damaged)?;
        let (certificate_bytes, certificate_signature) =
            rest.split_at_checked(usize::from(u16::from_be_bytes(*length))).ok_or_else(damaged)?;

        let certificate = verify_certificate(certificate_bytes, certificate_signature, network, roots)
            .map_err(|e| anyhow!("{LEDGER_PROOF_VAR}: {e}"))?;
        let key = CompositeKeyPair::from_secrets(scalar, seed)?;
        ensure!(*key.public() == certificate.proof_key, "{LEDGER_PROOF_VAR}: its certificate is for another key");
        Ok(Self {
            key,
            certificate,
            certificate_bytes: certificate_bytes.to_vec(),
            certificate_signature: certificate_signature.to_vec(),
        })
    }

    pub fn certificate(&self) -> &ProofCertificate {
        &self.certificate
    }

    /// Vouches for the server `domain` ([`server_name`]), which has proven `image` and holds
    /// `connection_key`, from `now` on for an hour, or until the certificate ends.
    ///
    /// # Errors
    /// While the certificate is not valid, and when a name is not valid.
    pub fn statement(
        &self,
        domain: &str,
        image: &str,
        connection_key: CompositePublicKey,
        ledger_public_keys: Vec<PartyPublicKey>,
        now: u64,
    ) -> Result<SignedStatement> {
        ensure!(now < self.certificate.not_after, "the certificate in {LEDGER_PROOF_VAR} has ended");
        check_times("certificate", self.certificate.not_before, self.certificate.not_after, now)
            .map_err(|e| anyhow!("{e}"))?;
        let statement = RpcStatement {
            network: self.certificate.network.clone(),
            domain: domain.to_owned(),
            image: image.to_owned(),
            connection_key,
            ledger_public_keys,
            issued_at: now,
            expires_at: now.saturating_add(MAX_STATEMENT_SECS).min(self.certificate.not_after),
        }
        .canonical_bytes()?;
        let statement_signature = self.key.sign(&statement)?;
        Ok(SignedStatement {
            certificate: self.certificate_bytes.clone(),
            certificate_signature: self.certificate_signature.clone(),
            statement,
            statement_signature,
        })
    }
}

/// The certificate for a new proof key, and its text to have signed by the root: both halves of the
/// root sign [`signing_hash`] of the text.
///
/// # Errors
/// When a field is not valid.
pub fn new_certificate(
    network: &str,
    root: CompositePublicKey,
    proof_key: CompositePublicKey,
    now: u64,
    valid_secs: u64,
) -> Result<Vec<u8>> {
    ProofCertificate {
        network: network.to_owned(),
        root,
        proof_key,
        not_before: now,
        not_after: now.saturating_add(valid_secs),
    }
    .canonical_bytes()
}

/// Wipes the secrets a caller drew for [`CompositeKeyPair::from_secrets`].
pub fn wipe(scalar: &mut [u8; SCALAR_BYTES], seed: &mut [u8; SEED_BYTES]) {
    scalar.zeroize();
    seed.zeroize();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger_roots::LEDGER_ROOTS;

    const DOMAIN: &str = "rpc.example.com";
    const IMAGE: &str = "devnet-202701011743-5c6032b-408ffad3";
    const NOW: u64 = 1_800_000_000;
    const DAY: u64 = 24 * 3600;
    const CHANNEL: [u8; CHANNEL_BYTES] = [7; CHANNEL_BYTES];

    fn secrets(label: &str) -> ([u8; 48], [u8; 32]) {
        (
            test_keys::p384::scalar(format!("rpc_proof.{label}.p384")),
            test_keys::mldsa65::seed(format!("rpc_proof.{label}.mldsa65")),
        )
    }

    fn pair(label: &str) -> CompositeKeyPair {
        let (scalar, seed) = secrets(label);
        CompositeKeyPair::from_secrets(&scalar, &seed).unwrap()
    }

    fn known(label: &str, network: &'static str) -> LedgerRoot {
        LedgerRoot { network, sha256: pair(label).public().root_sha256().unwrap() }
    }

    fn ledger_key(label: &str) -> PartyPublicKey {
        let key = test_keys::ed25519::signing_key(format!("rpc_proof.{label}"));
        PartyPublicKey::from_bytes(key.verifying_key().as_bytes()).unwrap()
    }

    /// The value of `LEDGER_PROOF` for the key `proof`, certified by `root`.
    fn line(root: &str, proof: &str, network: &str, from: u64) -> Zeroizing<String> {
        let certificate =
            new_certificate(network, pair(root).public().clone(), pair(proof).public().clone(), from, 365 * DAY).unwrap();
        let signature = pair(root).sign(&certificate).unwrap();
        let (scalar, seed) = secrets(proof);
        LedgerProof::encode(&scalar, &seed, &certificate, &signature).unwrap()
    }

    fn ledger(root: &str, proof: &str, from: u64) -> LedgerProof {
        LedgerProof::parse(&line(root, proof, "devnet", from), "devnet", &[known(root, "devnet")]).unwrap()
    }

    fn signed(ledger: &LedgerProof) -> SignedStatement {
        ledger
            .statement(DOMAIN, IMAGE, pair("rpc").public().clone(), vec![ledger_key("answers")], NOW)
            .unwrap()
    }

    fn block_of(signed: SignedStatement, signer: &str, channel: &[u8; CHANNEL_BYTES]) -> ProofBlock {
        let connection_signature = pair(signer).sign(&connection_canonical(channel, &signed.statement)).unwrap();
        ProofBlock { signed, connection_signature }
    }

    fn good() -> ProofBlock {
        block_of(signed(&ledger("root", "proof", NOW - DAY)), "rpc", &CHANNEL)
    }

    fn check<'a>(block: &ProofBlock, change: impl FnOnce(&mut Expected<'a>)) -> Result<VerifiedStatement, ProofError> {
        static ROOTS: std::sync::OnceLock<[LedgerRoot; 2]> = std::sync::OnceLock::new();
        let mut expected = Expected {
            network: "devnet",
            domain: DOMAIN,
            roots: ROOTS.get_or_init(|| [known("root", "devnet"), known("spare", "devnet")]),
            ledger_public_key: None,
            newest_certificate: 0,
            now: NOW + 60,
        };
        change(&mut expected);
        block.verify(&CHANNEL, &expected)
    }

    #[test]
    fn a_genuine_proof_holds_and_survives_the_wire() {
        let block = good();
        let sent = ProofBlock::encode(Some(&block)).unwrap();
        let (header, body) = sent.split_first_chunk::<BLOCK_HEADER_BYTES>().unwrap();
        assert_eq!(block_length(*header).unwrap(), body.len());
        assert!(body.len() < 20_000, "{} bytes", body.len());
        let received = ProofBlock::decode(body).unwrap().unwrap();
        assert_eq!(received, block);
        let verified = check(&received, |_| {}).unwrap();
        assert_eq!(verified.statement.image, IMAGE);
        assert_eq!(verified.certificate.not_before, NOW - DAY);
        let key = ledger_key("answers");
        check(&received, |e| e.ledger_public_key = Some(&key)).unwrap();
    }

    #[test]
    fn a_spare_root_and_a_new_proof_key_hold() {
        check(&block_of(signed(&ledger("spare", "proof", NOW - DAY)), "rpc", &CHANNEL), |_| {}).unwrap();
        let newer = block_of(signed(&ledger("root", "proof-2", NOW - 10)), "rpc", &CHANNEL);
        check(&newer, |e| e.newest_certificate = NOW - DAY).unwrap();
        check(&newer, |e| e.newest_certificate = NOW - 10).unwrap();
        assert_eq!(check(&good(), |e| e.newest_certificate = NOW - 10), Err(ProofError::Superseded));
    }

    #[test]
    fn the_proof_of_another_connection_or_an_earlier_start_is_refused() {
        let signed = signed(&ledger("root", "proof", NOW - DAY));
        let other_connection = block_of(signed.clone(), "rpc", &[8; CHANNEL_BYTES]);
        assert_eq!(check(&other_connection, |_| {}), Err(ProofError::Signature("connection")));
        let other_key = block_of(signed, "rpc-of-the-last-start", &CHANNEL);
        assert_eq!(check(&other_key, |_| {}), Err(ProofError::Signature("connection")));
    }

    #[test]
    fn roots_count_only_when_known_and_only_for_their_network() {
        let stranger = block_of(signed(&ledger("stranger", "proof", NOW - DAY)), "rpc", &CHANNEL);
        assert_eq!(check(&stranger, |_| {}), Err(ProofError::UnknownRoot));
        assert_eq!(check(&good(), |e| e.roots = &[]), Err(ProofError::UnknownRoot));
        let elsewhere = [known("root", "mainnet")];
        assert_eq!(check(&good(), |e| e.roots = &elsewhere), Err(ProofError::UnknownRoot));

        // The devnet root signs a certificate that says mainnet.
        let certificate = new_certificate(
            "mainnet",
            pair("root").public().clone(),
            pair("proof").public().clone(),
            NOW - DAY,
            365 * DAY,
        )
        .unwrap();
        let mut block = good();
        block.signed.certificate_signature = pair("root").sign(&certificate).unwrap();
        block.signed.certificate = certificate;
        let roots = [known("root", "devnet"), known("mainnet-root", "mainnet")];
        let as_mainnet = check(&block, |e| {
            e.network = "mainnet";
            e.roots = &roots;
        });
        assert_eq!(as_mainnet, Err(ProofError::UnknownRoot));
        assert_eq!(check(&block, |_| {}), Err(ProofError::Network("mainnet".into())));
    }

    #[test]
    fn another_network_server_or_ledger_key_is_refused() {
        assert_eq!(check(&good(), |e| e.network = "mainnet"), Err(ProofError::Network("devnet".into())));
        assert_eq!(check(&good(), |e| e.domain = "rpc.example.org"), Err(ProofError::Domain(DOMAIN.into())));
        let other = ledger_key("another");
        assert_eq!(check(&good(), |e| e.ledger_public_key = Some(&other)), Err(ProofError::LedgerKey));
    }

    #[test]
    fn a_statement_of_another_network_than_its_certificate_is_refused() {
        let ledger = ledger("root", "proof", NOW - DAY);
        let mut signed = signed(&ledger);
        let mut statement = RpcStatement::parse_canonical(&signed.statement).unwrap();
        statement.network = "testnet".into();
        signed.statement = statement.canonical_bytes().unwrap();
        signed.statement_signature = pair("proof").sign(&signed.statement).unwrap();
        let block = block_of(signed, "rpc", &CHANNEL);
        assert_eq!(check(&block, |_| {}), Err(ProofError::Network("testnet".into())));
    }

    #[test]
    fn times_are_checked_with_five_minutes_of_tolerance() {
        let (issued, ends) = (NOW, NOW + MAX_STATEMENT_SECS);
        for (now, expected) in [
            (issued - CLOCK_SKEW_SECS, Ok(())),
            (issued - CLOCK_SKEW_SECS - 1, Err(ProofError::TooEarly("statement", issued))),
            (ends + CLOCK_SKEW_SECS, Ok(())),
            (ends + CLOCK_SKEW_SECS + 1, Err(ProofError::Ended("statement", ends))),
        ] {
            assert_eq!(check(&good(), |e| e.now = now).map(drop), expected, "{now}");
        }
        let (from, until) = (NOW - DAY, NOW - DAY + 365 * DAY);
        assert_eq!(
            check(&good(), |e| e.now = from - CLOCK_SKEW_SECS - 1).map(drop),
            Err(ProofError::TooEarly("certificate", from))
        );
        assert_eq!(
            check(&good(), |e| e.now = until + CLOCK_SKEW_SECS + 1).map(drop),
            Err(ProofError::Ended("certificate", until))
        );
    }

    /// Swaps one half of a framed signature for that of another key.
    fn with_half(signature: &[u8], other: &[u8], p384: bool) -> Vec<u8> {
        let (own_p384, own_mldsa65) = crate::decode_composite_p384_mldsa65_signature(signature).unwrap();
        let (their_p384, their_mldsa65) = crate::decode_composite_p384_mldsa65_signature(other).unwrap();
        if p384 {
            encode_composite_p384_mldsa65_signature(their_p384, own_mldsa65).unwrap()
        } else {
            encode_composite_p384_mldsa65_signature(own_p384, their_mldsa65).unwrap()
        }
    }

    #[test]
    fn one_valid_half_is_not_enough_in_any_of_the_three_signatures() {
        let block = good();
        let forger = pair("forger");
        for p384 in [true, false] {
            let mut forged = block.clone();
            let theirs = forger.sign(&forged.signed.certificate).unwrap();
            forged.signed.certificate_signature = with_half(&forged.signed.certificate_signature, &theirs, p384);
            assert_eq!(check(&forged, |_| {}), Err(ProofError::Signature("certificate")));

            let mut forged = block.clone();
            let theirs = forger.sign(&forged.signed.statement).unwrap();
            forged.signed.statement_signature = with_half(&forged.signed.statement_signature, &theirs, p384);
            assert_eq!(check(&forged, |_| {}), Err(ProofError::Signature("statement")));

            let mut forged = block.clone();
            let theirs = forger.sign(&connection_canonical(&CHANNEL, &forged.signed.statement)).unwrap();
            forged.connection_signature = with_half(&forged.connection_signature, &theirs, p384);
            assert_eq!(check(&forged, |_| {}), Err(ProofError::Signature("connection")));
        }
    }

    #[test]
    fn no_changed_byte_passes() {
        let sent = ProofBlock::encode(Some(&good())).unwrap();
        // Every 97th byte, which reaches all five parts; each check verifies up to six signatures.
        for at in (BLOCK_HEADER_BYTES..sent.len()).step_by(97) {
            let mut changed = sent.clone();
            changed[at] ^= 1;
            let holds = ProofBlock::decode(&changed[BLOCK_HEADER_BYTES..])
                .ok()
                .flatten()
                .is_some_and(|block| check(&block, |_| {}).is_ok());
            assert!(!holds, "byte {at}");
        }
    }

    #[test]
    fn blocks_that_are_empty_cut_off_or_too_long() {
        let empty = ProofBlock::encode(None).unwrap();
        assert_eq!(empty, [0; BLOCK_HEADER_BYTES]);
        assert_eq!(ProofBlock::decode(&[]), Ok(None));
        assert_eq!(block_length((MAX_BLOCK_BYTES as u32).to_be_bytes()), Ok(MAX_BLOCK_BYTES));
        assert!(block_length((MAX_BLOCK_BYTES as u32 + 1).to_be_bytes()).is_err());
        assert!(block_length([0xff; 4]).is_err());
        let sent = ProofBlock::encode(Some(&good())).unwrap();
        let body = &sent[BLOCK_HEADER_BYTES..];
        for cut in [1, 2, 3, 500, body.len() - 1] {
            assert!(ProofBlock::decode(&body[..cut]).is_err(), "{cut} bytes");
        }
        assert!(ProofBlock::decode(&[body, &[0]].concat()).is_err());
    }

    #[test]
    fn texts_have_one_valid_form() {
        let signed = signed(&ledger("root", "proof", NOW - DAY));
        for (bytes, parse) in [
            (&signed.certificate, (|b| ProofCertificate::parse_canonical(b).map(drop)) as fn(&[u8]) -> Result<()>),
            (&signed.statement, |b| RpcStatement::parse_canonical(b).map(drop)),
        ] {
            let text = String::from_utf8(bytes.clone()).unwrap();
            parse(text.as_bytes()).unwrap();
            for other in [
                format!("{text}\n"),
                format!(" {text}"),
                text.replace("network=devnet", "network=Devnet"),
                text.replace("network=devnet", "network= devnet"),
                text.replace("=18", "=018"),
                text.replace("=18", "=+18"),
                text.replace('\n', "\r\n"),
                text.replace(".v1", ".v2"),
                String::new(),
            ] {
                assert!(parse(other.as_bytes()).is_err(), "{other}");
            }
        }
        // A text of one kind never passes as another.
        assert!(RpcStatement::parse_canonical(&signed.certificate).is_err());
        assert!(ProofCertificate::parse_canonical(&signed.statement).is_err());
    }

    #[test]
    fn lengths_of_validity_are_limited() {
        let (root, proof) = (pair("root").public().clone(), pair("proof").public().clone());
        let certificate = |secs| new_certificate("devnet", root.clone(), proof.clone(), NOW, secs);
        certificate(MAX_CERTIFICATE_SECS).unwrap();
        assert!(certificate(MAX_CERTIFICATE_SECS + 1).is_err());
        assert!(certificate(0).is_err());
        assert!(new_certificate("local", root.clone(), proof, NOW, DAY).is_err());
        assert!(new_certificate("devnet", root.clone(), root, NOW, DAY).is_err());
        let mut statement = RpcStatement::parse_canonical(&signed(&ledger("root", "proof", NOW - DAY)).statement).unwrap();
        statement.expires_at += 1;
        assert!(statement.canonical_bytes().is_err());
        statement.expires_at = statement.issued_at;
        assert!(statement.canonical_bytes().is_err());
    }

    #[test]
    fn a_statement_ends_with_its_certificate_and_none_follows() {
        let ledger = ledger("root", "proof", NOW - DAY);
        let ends = ledger.certificate().not_after;
        let give = |now| ledger.statement(DOMAIN, IMAGE, pair("rpc").public().clone(), vec![ledger_key("answers")], now);
        let last = RpcStatement::parse_canonical(&give(ends - 10).unwrap().statement).unwrap();
        assert_eq!(last.expires_at, ends);
        assert!(give(ends).is_err());
        assert!(give(NOW - DAY - CLOCK_SKEW_SECS - 1).is_err());
        for (domain, image) in [("", IMAGE), ("Rpc.example.com", IMAGE), ("a b", IMAGE), ("a\nb", IMAGE), (DOMAIN, ""), (DOMAIN, "A")] {
            let given = ledger.statement(domain, image, pair("rpc").public().clone(), vec![ledger_key("answers")], NOW);
            assert!(given.is_err(), "{domain:?} {image:?}");
        }
        assert!(ledger.statement(DOMAIN, IMAGE, pair("rpc").public().clone(), vec![], NOW).is_err());
    }

    #[test]
    fn the_ledgers_line_is_checked_as_a_whole() {
        let line = line("root", "proof", "devnet", NOW - DAY);
        let roots = [known("root", "devnet")];
        assert!(line.len() < 16_000 && !line.contains(char::is_whitespace), "{} characters", line.len());
        LedgerProof::parse(&format!(" {}\n", line.as_str()), "devnet", &roots).unwrap();
        let error = |value: &str, network: &str, roots: &[LedgerRoot]| LedgerProof::parse(value, network, roots).unwrap_err().to_string();
        let middle = line.len() / 2;
        let mut flipped = line.to_string().into_bytes();
        flipped[middle] = if flipped[middle] == b'A' { b'B' } else { b'A' };
        for damaged in [
            "",
            "LP1.",
            line.get(..line.len() - 1).unwrap(),
            line.get(..middle).unwrap(),
            line.strip_prefix(LINE_PREFIX).unwrap(),
            &format!("{}A", line.as_str()),
            std::str::from_utf8(&flipped).unwrap(),
        ] {
            let why = error(damaged, "devnet", &roots);
            assert!(why.contains("damaged or cut off"), "{why}");
            assert!(damaged.get(..20).is_none_or(|start| !why.contains(start)), "the text quotes the value");
        }
        assert!(error(&line, "mainnet", &roots).contains("for the network devnet"));
        assert!(error(&line, "devnet", &[]).contains("not signed by a known root"));
    }

    #[test]
    fn a_line_is_only_made_of_parts_that_belong_together() {
        let certificate =
            new_certificate("devnet", pair("root").public().clone(), pair("proof").public().clone(), NOW, DAY).unwrap();
        let signature = pair("root").sign(&certificate).unwrap();
        let (scalar, seed) = secrets("proof");
        LedgerProof::encode(&scalar, &seed, &certificate, &signature).unwrap();
        let (other, _) = secrets("proof-2");
        assert!(LedgerProof::encode(&other, &seed, &certificate, &signature).is_err());
        assert!(LedgerProof::encode(&scalar, &seed, &certificate, &pair("stranger").sign(&certificate).unwrap()).is_err());
    }

    #[test]
    fn server_names_are_those_of_urls() {
        for (host, name) in [
            ("RPC.Example.com", "rpc.example.com"),
            ("rpc.example.com.", "rpc.example.com"),
            ("[2A05:D014::443]", "2a05:d014::443"),
            ("127.0.0.1", "127.0.0.1"),
        ] {
            assert_eq!(server_name(host).unwrap(), name);
        }
        for host in ["", "[]", ".", "a b", "a/b", "rpc.example.com\n.evil", "ü.example.com", &"a".repeat(254)] {
            assert!(server_name(host).is_err(), "{host:?}");
        }
    }

    #[test]
    fn a_built_in_root_is_for_a_real_network_and_named_once() {
        for (at, root) in LEDGER_ROOTS.iter().enumerate() {
            check_network(root.network).unwrap();
            assert_ne!(root.sha256, [0; 32]);
            assert!(LEDGER_ROOTS[..at].iter().all(|other| other.sha256 != root.sha256));
        }
    }

    #[test]
    fn mainnet_has_two_built_in_roots_and_devnet_one() {
        let starts = |network| {
            let roots = LEDGER_ROOTS.iter().filter(|root| root.network == network);
            roots.map(|root| hex::encode(&root.sha256[..4])).collect::<Vec<_>>()
        };
        // As the names of the keys' entries in the password manager end, after `1220`.
        assert_eq!(starts("mainnet"), ["6581b6c9", "eea41e95"]);
        assert_eq!(starts("devnet"), ["5b63c894"]);
        assert!(starts("testnet").is_empty());
    }

    #[test]
    fn the_built_in_roots_refuse_what_another_root_has_signed() {
        for network in ["mainnet", "devnet"] {
            let line = line("stranger", "proof", network, NOW - DAY);
            let ledger = LedgerProof::parse(&line, network, &[known("stranger", network)]).unwrap();
            let signed = ledger
                .statement(DOMAIN, IMAGE, pair("rpc").public().clone(), vec![ledger_key("answers")], NOW)
                .unwrap();
            let refused = check(&block_of(signed, "rpc", &CHANNEL), |e| {
                e.network = network;
                e.roots = LEDGER_ROOTS;
            });
            assert_eq!(refused, Err(ProofError::UnknownRoot), "{network}");
            assert!(LedgerProof::parse(&line, network, LEDGER_ROOTS).is_err(), "{network}");
        }
    }
}
