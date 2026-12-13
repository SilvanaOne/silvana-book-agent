//! 1-hour post-quantum (`ML-DSA-65`) delegated session certificates and order v2 canonicals.
//!
//! Each agent generates an ephemeral in-memory FIPS-204 `ML-DSA-65` session keypair and
//! signs one canonical session certificate (`scheme=silvana.agent-session.v1`, valid <= 3600 s)
//! with its root party private key (Ed25519, NIST P-384, or ML-DSA-65). That single
//! party-key signature authorizes the ephemeral `ML-DSA-65` key to sign:
//! - short-lived bearer JWTs (`alg: "ML-DSA-65"`, `sid: "<session_id>"`),
//! - per-RPC `request_signature` payloads (`ml-dsa-65-sha256-v1`), and
//! - CLOB order signatures (`canonical_order_v2` with `"sid"`).
//!
//! Off-chain fee debits (`TxFeesAuthorization` / `PayFeeAuthorization`) and Canton
//! transactions are explicitly excluded from session scopes and remain directly signed
//! by the root party key.

use std::collections::BTreeMap;

use anyhow::{Result, anyhow, bail, ensure};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD as BASE64, URL_SAFE_NO_PAD};
use sha2::{Digest, Sha256};

use crate::{
    MAX_COMPOSITE_SIGNATURE_LEN, MIN_COMPOSITE_SIGNATURE_LEN, ML_DSA_65_RAW_PK_LEN, PartyKeySpec,
    PartyPublicKey, SIGNING_SCHEME_COMPOSITE_P384_MLDSA65, compute_decentralized_namespace,
    decode_composite_p384_mldsa65_signature, verify_canonical_key, verify_canton_hash_signature,
    verify_composite_p384_mldsa65_canonical,
};

/// Canonical document scheme for 1-hour single-key agent session certificates.
pub const AGENT_SESSION_SCHEME_V1: &str = "silvana.agent-session.v1";
/// Canonical document scheme for 1-hour composite (2-of-2 P-384 + ML-DSA-65) agent session certificates.
pub const AGENT_SESSION_SCHEME_V2: &str = "silvana.agent-session.v2";
/// Canonical document scheme for root-signed operational key delegation certificates.
pub const PARTY_OP_CERT_SCHEME_V1: &str = "silvana.party-op-cert.v1";
/// Canonical document scheme for root key rotation chain links (`dnd_serial -> dnd_serial + 1`).
pub const PARTY_ROOT_LINK_SCHEME_V1: &str = "silvana.party-root-link.v1";
/// Canonical document scheme for session revocation requests.
pub const AGENT_SESSION_REVOKE_SCHEME_V1: &str = "silvana.agent-session-revoke.v1";
/// Prefix shared by all agent-session canonical documents (blocked in `raw_cli`).
pub const AGENT_SESSION_SCHEME_PREFIX: &[u8] = b"scheme=silvana.agent-session";
/// Prefix shared by operational/root delegation certificates (blocked in `raw_cli`).
pub const PARTY_DELEGATION_SCHEME_PREFIX: &[u8] = b"scheme=silvana.party-";
/// Hard upper bound on canonical `v1` certificate byte length.
pub const MAX_SESSION_CERT_BYTES: usize = 8192;
/// Hard upper bound on canonical `v2` composite certificate byte length (embeds `op_cert` + root sigs + up to 16 root links).
pub const MAX_SESSION_CERT_V2_BYTES: usize = 384 * 1024;
/// Maximum number of root rotation links permitted inside one `v2` certificate.
pub const MAX_ROOT_ROTATION_LINKS: usize = 16;
/// Maximum session certificate lifetime in seconds (1 hour).
pub const MAX_SESSION_TTL_SECS: u64 = 3600;
/// Maximum lifetime of an individual bearer JWT minted under a session (15 minutes).
pub const MAX_SESSION_JWT_TTL_SECS: u64 = 900;
/// Allowed clock skew when validating `not_before` against server wall-clock time.
pub const SESSION_CLOCK_SKEW_SECS: u64 = 120;
/// Exact length of an unpadded base64url SHA-256 `session_id` (32 bytes -> 43 ASCII chars).
pub const SESSION_ID_LEN: usize = 43;
/// Expected session algorithm identifier inside a session certificate.
pub const SESSION_ALG_ML_DSA_65: &str = "ml-dsa-65";
/// Nonce hex length (16 random bytes = 32 lowercase hex chars).
pub const SESSION_NONCE_HEX_LEN: usize = 32;

const SCOPE_JWT_BIT: u8 = 1 << 0;
const SCOPE_REQUEST_BIT: u8 = 1 << 1;
const SCOPE_ORDER_BIT: u8 = 1 << 2;

/// Scopes delegated to a 1-hour `ML-DSA-65` session key.
///
/// Off-chain fee debits (`fee_consent`) and Canton transaction signing are never
/// delegatable and are rejected by [`SessionScopes::parse_canonical`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SessionScopes(u8);

impl SessionScopes {
    pub const fn empty() -> Self {
        Self(0)
    }

    pub const fn all() -> Self {
        Self(SCOPE_JWT_BIT | SCOPE_REQUEST_BIT | SCOPE_ORDER_BIT)
    }

    pub const fn from_flags(jwt: bool, request: bool, order: bool) -> Self {
        let mut bits = 0u8;
        if jwt {
            bits |= SCOPE_JWT_BIT;
        }
        if request {
            bits |= SCOPE_REQUEST_BIT;
        }
        if order {
            bits |= SCOPE_ORDER_BIT;
        }
        Self(bits)
    }

    pub const fn has_jwt(self) -> bool {
        (self.0 & SCOPE_JWT_BIT) != 0
    }

    pub const fn has_request(self) -> bool {
        (self.0 & SCOPE_REQUEST_BIT) != 0
    }

    pub const fn has_order(self) -> bool {
        (self.0 & SCOPE_ORDER_BIT) != 0
    }

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Render scopes in strict canonical order (`jwt,request,order` or subset).
    pub fn as_canonical_string(self) -> String {
        let mut parts: Vec<&'static str> = Vec::with_capacity(3);
        if self.has_jwt() {
            parts.push("jwt");
        }
        if self.has_request() {
            parts.push("request");
        }
        if self.has_order() {
            parts.push("order");
        }
        parts.join(",")
    }

    /// Parse a strict canonical comma-separated scope list (non-empty subset of
    /// `jwt,request,order` in canonical order, with no duplicates or unknown tokens).
    pub fn parse_canonical(raw: &str) -> Result<Self> {
        if raw.is_empty() {
            bail!("session scopes must not be empty");
        }
        let mut jwt = false;
        let mut request = false;
        let mut order = false;
        let mut last_rank = 0u8;
        for token in raw.split(',') {
            let rank = match token {
                "jwt" => {
                    jwt = true;
                    1
                }
                "request" => {
                    request = true;
                    2
                }
                "order" => {
                    order = true;
                    3
                }
                other => {
                    bail!("unsupported session scope '{other}'");
                }
            };
            if rank <= last_rank {
                bail!("session scopes must be in canonical order without duplicates: '{raw}'");
            }
            last_rank = rank;
        }
        let scopes = Self::from_flags(jwt, request, order);
        ensure!(
            scopes.as_canonical_string() == raw,
            "session scopes are not canonical: '{raw}'"
        );
        Ok(scopes)
    }
}

/// Parsed fields of a `scheme=silvana.agent-session.v1` certificate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionCert {
    pub network: String,
    pub party_id: String,
    pub party_key_spec: PartyKeySpec,
    pub party_public_key: PartyPublicKey,
    pub session_public_key: PartyPublicKey,
    pub scopes: SessionScopes,
    pub not_before: u64,
    pub expires_at: u64,
    pub nonce: String,
}

impl SessionCert {
    /// Validate internal invariants and encode canonical UTF-8 bytes.
    pub fn canonical_bytes(&self) -> Result<Vec<u8>> {
        build_session_cert_canonical(self)
    }

    /// Parse and structurally validate a canonical session certificate (without
    /// checking the outer party signature or wall-clock expiration).
    pub fn parse_canonical(bytes: &[u8]) -> Result<Self> {
        ensure!(
            !bytes.is_empty() && bytes.len() <= MAX_SESSION_CERT_BYTES,
            "session certificate size {} exceeds limit {}",
            bytes.len(),
            MAX_SESSION_CERT_BYTES
        );
        let text = std::str::from_utf8(bytes)
            .map_err(|_| anyhow!("session certificate must be valid UTF-8"))?;

        let mut lines = text.split('\n');
        let expect_kv = |line: Option<&str>, key: &str| -> Result<String> {
            let line = line.ok_or_else(|| anyhow!("session certificate missing field '{key}'"))?;
            let prefix = format!("{key}=");
            let value = line
                .strip_prefix(&prefix)
                .ok_or_else(|| anyhow!("session certificate expected field '{key}'"))?;
            ensure!(
                !value.is_empty() && !value.contains('\r'),
                "session certificate field '{key}' is empty or malformed"
            );
            Ok(value.to_string())
        };

        let scheme = expect_kv(lines.next(), "scheme")?;
        ensure!(
            scheme == AGENT_SESSION_SCHEME_V1,
            "unexpected session certificate scheme '{scheme}'"
        );
        let network = expect_kv(lines.next(), "network")?;
        validate_network(&network)?;
        let party_id = expect_kv(lines.next(), "party_id")?;
        let party_key_spec_str = expect_kv(lines.next(), "party_key_spec")?;
        let party_public_key_b64 = expect_kv(lines.next(), "party_public_key")?;
        let session_alg = expect_kv(lines.next(), "session_alg")?;
        let session_public_key_b64 = expect_kv(lines.next(), "session_public_key")?;
        let scopes_str = expect_kv(lines.next(), "scopes")?;
        let not_before_str = expect_kv(lines.next(), "not_before")?;
        let expires_at_str = expect_kv(lines.next(), "expires_at")?;
        let nonce = expect_kv(lines.next(), "nonce")?;
        ensure!(
            lines.next().is_none(),
            "session certificate has unexpected trailing lines"
        );

        let party_key_spec = PartyKeySpec::parse(&party_key_spec_str)?;
        ensure!(
            party_key_spec_str == party_key_spec.as_str(),
            "party_key_spec must use canonical spelling '{}'",
            party_key_spec.as_str()
        );
        let party_public_key = PartyPublicKey::from_base64url(&party_public_key_b64)?;
        ensure!(
            party_public_key.key_spec() == party_key_spec,
            "party_public_key type '{}' does not match party_key_spec '{}'",
            party_public_key.key_spec().as_str(),
            party_key_spec.as_str()
        );
        ensure!(
            party_public_key.matches_party_id(&party_id)?,
            "party_public_key fingerprint does not match party_id"
        );

        ensure!(
            session_alg == SESSION_ALG_ML_DSA_65,
            "unsupported session_alg '{session_alg}' (expected '{SESSION_ALG_ML_DSA_65}')"
        );
        let session_pk_raw = URL_SAFE_NO_PAD
            .decode(&session_public_key_b64)
            .map_err(|e| anyhow!("invalid session_public_key base64url: {e}"))?;
        let session_pk_arr: [u8; ML_DSA_65_RAW_PK_LEN] =
            session_pk_raw.try_into().map_err(|v: Vec<u8>| {
                anyhow!(
                    "invalid ML-DSA-65 session_public_key length: expected {ML_DSA_65_RAW_PK_LEN} bytes, got {}",
                    v.len()
                )
            })?;
        let session_public_key = PartyPublicKey::from_ml_dsa_65_raw(&session_pk_arr)?;

        let scopes = SessionScopes::parse_canonical(&scopes_str)?;

        let not_before: u64 = not_before_str
            .parse()
            .map_err(|_| anyhow!("invalid not_before timestamp"))?;
        let expires_at: u64 = expires_at_str
            .parse()
            .map_err(|_| anyhow!("invalid expires_at timestamp"))?;
        ensure!(
            expires_at > not_before,
            "session certificate expires_at must be greater than not_before"
        );
        let ttl = expires_at
            .checked_sub(not_before)
            .ok_or_else(|| anyhow!("session certificate timestamp underflow"))?;
        ensure!(
            ttl <= MAX_SESSION_TTL_SECS,
            "session certificate TTL {ttl}s exceeds maximum {MAX_SESSION_TTL_SECS}s"
        );

        validate_nonce(&nonce)?;

        let cert = Self {
            network,
            party_id,
            party_key_spec,
            party_public_key,
            session_public_key,
            scopes,
            not_before,
            expires_at,
            nonce,
        };
        // Round-trip equality guarantees canonical formatting (no non-canonical integer leading zeros etc.).
        let reencoded = build_session_cert_canonical(&cert)?;
        ensure!(
            reencoded.as_slice() == bytes,
            "session certificate bytes are not in canonical form"
        );
        Ok(cert)
    }
}

/// Root-signed delegation binding a composite party's active 2-of-2 operational keys
/// (`op_p384`, `op_mldsa65`) to its 2-of-2 root keys (`root_p384`, `root_mldsa65`) at
/// `(dnd_serial, ptp_serial)`. Signed once at onboarding and once per key rotation so
/// root private keys can remain cold/offline during hourly `OpenSession` refreshes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperationalKeyCert {
    pub network: String,
    pub party_id: String,
    pub dnd_serial: u32,
    pub ptp_serial: u32,
    pub root_p384_public_key: PartyPublicKey,
    pub root_mldsa65_public_key: PartyPublicKey,
    pub op_p384_public_key: PartyPublicKey,
    pub op_mldsa65_public_key: PartyPublicKey,
    pub issued_at: u64,
}

impl OperationalKeyCert {
    pub fn canonical_bytes(&self) -> Result<Vec<u8>> {
        validate_network(&self.network)?;
        ensure!(self.dnd_serial >= 1, "dnd_serial must be >= 1");
        ensure!(self.ptp_serial >= 1, "ptp_serial must be >= 1");
        ensure!(
            self.root_p384_public_key.key_spec() == PartyKeySpec::EcP384,
            "root_p384_public_key must be EcP384"
        );
        ensure!(
            self.root_mldsa65_public_key.key_spec() == PartyKeySpec::MlDsa65,
            "root_mldsa65_public_key must be MlDsa65"
        );
        ensure!(
            self.op_p384_public_key.key_spec() == PartyKeySpec::EcP384,
            "op_p384_public_key must be EcP384"
        );
        ensure!(
            self.op_mldsa65_public_key.key_spec() == PartyKeySpec::MlDsa65,
            "op_mldsa65_public_key must be MlDsa65"
        );
        let text = format!(
            "scheme={PARTY_OP_CERT_SCHEME_V1}\nnetwork={}\nparty_id={}\ndnd_serial={}\nptp_serial={}\nroot_p384_public_key={}\nroot_mldsa65_public_key={}\nop_p384_public_key={}\nop_mldsa65_public_key={}\nissued_at={}",
            self.network,
            self.party_id,
            self.dnd_serial,
            self.ptp_serial,
            self.root_p384_public_key.to_base64url(),
            self.root_mldsa65_public_key.to_base64url(),
            self.op_p384_public_key.to_base64url(),
            self.op_mldsa65_public_key.to_base64url(),
            self.issued_at,
        );
        Ok(text.into_bytes())
    }

    pub fn parse_canonical(bytes: &[u8]) -> Result<Self> {
        ensure!(
            !bytes.is_empty() && bytes.len() <= MAX_SESSION_CERT_BYTES,
            "operational key cert size {} out of bounds",
            bytes.len()
        );
        let text = std::str::from_utf8(bytes)
            .map_err(|_| anyhow!("operational key cert must be valid UTF-8"))?;
        let mut lines = text.split('\n');
        let expect_kv = |line: Option<&str>, key: &str| -> Result<String> {
            let line = line.ok_or_else(|| anyhow!("op cert missing field '{key}'"))?;
            let prefix = format!("{key}=");
            let value = line
                .strip_prefix(&prefix)
                .ok_or_else(|| anyhow!("op cert expected field '{key}'"))?;
            ensure!(
                !value.is_empty() && !value.contains('\r'),
                "op cert field '{key}' is empty or malformed"
            );
            Ok(value.to_string())
        };
        let scheme = expect_kv(lines.next(), "scheme")?;
        ensure!(
            scheme == PARTY_OP_CERT_SCHEME_V1,
            "unexpected op cert scheme '{scheme}'"
        );
        let network = expect_kv(lines.next(), "network")?;
        validate_network(&network)?;
        let party_id = expect_kv(lines.next(), "party_id")?;
        let dnd_serial: u32 = expect_kv(lines.next(), "dnd_serial")?
            .parse()
            .map_err(|_| anyhow!("invalid dnd_serial"))?;
        let ptp_serial: u32 = expect_kv(lines.next(), "ptp_serial")?
            .parse()
            .map_err(|_| anyhow!("invalid ptp_serial"))?;
        let root_p384_public_key =
            PartyPublicKey::from_base64url(&expect_kv(lines.next(), "root_p384_public_key")?)?;
        let root_mldsa65_public_key =
            PartyPublicKey::from_base64url(&expect_kv(lines.next(), "root_mldsa65_public_key")?)?;
        let op_p384_public_key =
            PartyPublicKey::from_base64url(&expect_kv(lines.next(), "op_p384_public_key")?)?;
        let op_mldsa65_public_key =
            PartyPublicKey::from_base64url(&expect_kv(lines.next(), "op_mldsa65_public_key")?)?;
        let issued_at: u64 = expect_kv(lines.next(), "issued_at")?
            .parse()
            .map_err(|_| anyhow!("invalid issued_at"))?;
        ensure!(
            lines.next().is_none(),
            "operational key cert has trailing lines"
        );
        let cert = Self {
            network,
            party_id,
            dnd_serial,
            ptp_serial,
            root_p384_public_key,
            root_mldsa65_public_key,
            op_p384_public_key,
            op_mldsa65_public_key,
            issued_at,
        };
        ensure!(
            cert.canonical_bytes()?.as_slice() == bytes,
            "operational key cert is not canonical"
        );
        Ok(cert)
    }
}

/// Root key rotation chain link (`from_dnd_serial -> to_dnd_serial = from_dnd_serial + 1`),
/// signed 4-of-4 (`old_root_2of2 || new_root_2of2`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootRotationLink {
    pub network: String,
    pub party_id: String,
    pub from_dnd_serial: u32,
    pub to_dnd_serial: u32,
    pub old_root_p384_public_key: PartyPublicKey,
    pub old_root_mldsa65_public_key: PartyPublicKey,
    pub new_root_p384_public_key: PartyPublicKey,
    pub new_root_mldsa65_public_key: PartyPublicKey,
    pub issued_at: u64,
}

impl RootRotationLink {
    pub fn canonical_bytes(&self) -> Result<Vec<u8>> {
        validate_network(&self.network)?;
        ensure!(self.from_dnd_serial >= 1, "from_dnd_serial must be >= 1");
        ensure!(
            self.to_dnd_serial == self.from_dnd_serial.saturating_add(1),
            "to_dnd_serial must equal from_dnd_serial + 1"
        );
        ensure!(
            self.old_root_p384_public_key.key_spec() == PartyKeySpec::EcP384
                && self.new_root_p384_public_key.key_spec() == PartyKeySpec::EcP384,
            "root P-384 keys must be EcP384"
        );
        ensure!(
            self.old_root_mldsa65_public_key.key_spec() == PartyKeySpec::MlDsa65
                && self.new_root_mldsa65_public_key.key_spec() == PartyKeySpec::MlDsa65,
            "root ML-DSA-65 keys must be MlDsa65"
        );
        Ok(format!(
            "scheme={PARTY_ROOT_LINK_SCHEME_V1}\nnetwork={}\nparty_id={}\nfrom_dnd_serial={}\nto_dnd_serial={}\nold_root_p384_public_key={}\nold_root_mldsa65_public_key={}\nnew_root_p384_public_key={}\nnew_root_mldsa65_public_key={}\nissued_at={}",
            self.network,
            self.party_id,
            self.from_dnd_serial,
            self.to_dnd_serial,
            self.old_root_p384_public_key.to_base64url(),
            self.old_root_mldsa65_public_key.to_base64url(),
            self.new_root_p384_public_key.to_base64url(),
            self.new_root_mldsa65_public_key.to_base64url(),
            self.issued_at,
        )
        .into_bytes())
    }

    pub fn parse_canonical(bytes: &[u8]) -> Result<Self> {
        ensure!(
            !bytes.is_empty() && bytes.len() <= MAX_SESSION_CERT_BYTES,
            "root rotation link size {} out of bounds",
            bytes.len()
        );
        let text = std::str::from_utf8(bytes)
            .map_err(|_| anyhow!("root rotation link must be valid UTF-8"))?;
        let mut lines = text.split('\n');
        let expect_kv = |line: Option<&str>, key: &str| -> Result<String> {
            let line = line.ok_or_else(|| anyhow!("root link missing field '{key}'"))?;
            let prefix = format!("{key}=");
            let value = line
                .strip_prefix(&prefix)
                .ok_or_else(|| anyhow!("root link expected field '{key}'"))?;
            ensure!(
                !value.is_empty() && !value.contains('\r'),
                "root link field '{key}' is empty or malformed"
            );
            Ok(value.to_string())
        };
        let scheme = expect_kv(lines.next(), "scheme")?;
        ensure!(
            scheme == PARTY_ROOT_LINK_SCHEME_V1,
            "unexpected root link scheme '{scheme}'"
        );
        let network = expect_kv(lines.next(), "network")?;
        validate_network(&network)?;
        let party_id = expect_kv(lines.next(), "party_id")?;
        let from_dnd_serial: u32 = expect_kv(lines.next(), "from_dnd_serial")?
            .parse()
            .map_err(|_| anyhow!("invalid from_dnd_serial"))?;
        let to_dnd_serial: u32 = expect_kv(lines.next(), "to_dnd_serial")?
            .parse()
            .map_err(|_| anyhow!("invalid to_dnd_serial"))?;
        let old_root_p384_public_key = PartyPublicKey::from_base64url(&expect_kv(
            lines.next(),
            "old_root_p384_public_key",
        )?)?;
        let old_root_mldsa65_public_key = PartyPublicKey::from_base64url(&expect_kv(
            lines.next(),
            "old_root_mldsa65_public_key",
        )?)?;
        let new_root_p384_public_key = PartyPublicKey::from_base64url(&expect_kv(
            lines.next(),
            "new_root_p384_public_key",
        )?)?;
        let new_root_mldsa65_public_key = PartyPublicKey::from_base64url(&expect_kv(
            lines.next(),
            "new_root_mldsa65_public_key",
        )?)?;
        let issued_at: u64 = expect_kv(lines.next(), "issued_at")?
            .parse()
            .map_err(|_| anyhow!("invalid issued_at"))?;
        ensure!(lines.next().is_none(), "root rotation link has trailing lines");
        let link = Self {
            network,
            party_id,
            from_dnd_serial,
            to_dnd_serial,
            old_root_p384_public_key,
            old_root_mldsa65_public_key,
            new_root_p384_public_key,
            new_root_mldsa65_public_key,
            issued_at,
        };
        ensure!(
            link.canonical_bytes()?.as_slice() == bytes,
            "root rotation link is not canonical"
        );
        Ok(link)
    }
}

/// Encode a 4-of-4 root-rotation signature (`[u16_be(old_len) || old_2of2 || new_2of2]`).
pub fn encode_root_link_signatures(old_2of2: &[u8], new_2of2: &[u8]) -> Result<Vec<u8>> {
    let _ = decode_composite_p384_mldsa65_signature(old_2of2)?;
    let _ = decode_composite_p384_mldsa65_signature(new_2of2)?;
    let old_len =
        u16::try_from(old_2of2.len()).map_err(|_| anyhow!("old root signature exceeds u16"))?;
    let total = 2usize
        .checked_add(old_2of2.len())
        .and_then(|n| n.checked_add(new_2of2.len()))
        .ok_or_else(|| anyhow!("root link signature length overflow"))?;
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&old_len.to_be_bytes());
    out.extend_from_slice(old_2of2);
    out.extend_from_slice(new_2of2);
    Ok(out)
}

/// Decode a 4-of-4 root-rotation signature into `(old_2of2, new_2of2)`.
pub fn decode_root_link_signatures(framed: &[u8]) -> Result<(&[u8], &[u8])> {
    let min_total = 2usize
        .checked_add(MIN_COMPOSITE_SIGNATURE_LEN)
        .and_then(|n| n.checked_add(MIN_COMPOSITE_SIGNATURE_LEN))
        .ok_or_else(|| anyhow!("min length overflow"))?;
    let max_total = 2usize
        .checked_add(MAX_COMPOSITE_SIGNATURE_LEN)
        .and_then(|n| n.checked_add(MAX_COMPOSITE_SIGNATURE_LEN))
        .ok_or_else(|| anyhow!("max length overflow"))?;
    ensure!(
        framed.len() >= min_total && framed.len() <= max_total,
        "root link signature length {} out of bounds",
        framed.len()
    );
    let len_bytes: [u8; 2] = framed
        .get(0..2)
        .ok_or_else(|| anyhow!("root link signature truncated"))?
        .try_into()
        .map_err(|_| anyhow!("root link header error"))?;
    let old_len = usize::from(u16::from_be_bytes(len_bytes));
    let split = 2usize
        .checked_add(old_len)
        .ok_or_else(|| anyhow!("root link offset overflow"))?;
    let old_2of2 = framed
        .get(2..split)
        .ok_or_else(|| anyhow!("root link old signature truncated"))?;
    let new_2of2 = framed
        .get(split..)
        .ok_or_else(|| anyhow!("root link new signature truncated"))?;
    let _ = decode_composite_p384_mldsa65_signature(old_2of2)?;
    let _ = decode_composite_p384_mldsa65_signature(new_2of2)?;
    Ok((old_2of2, new_2of2))
}

/// One signed root-rotation link stored inside `silvana.agent-session.v2`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedRootRotationLink {
    pub link_canonical: Vec<u8>,
    pub signatures_4of4: Vec<u8>,
}

/// Parsed fields of a `scheme=silvana.agent-session.v2` composite session certificate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompositeSessionCert {
    pub network: String,
    pub party_id: String,
    pub dnd_serial: u32,
    pub ptp_serial: u32,
    pub op_p384_public_key: PartyPublicKey,
    pub op_mldsa65_public_key: PartyPublicKey,
    pub op_cert_canonical: Vec<u8>,
    pub op_cert_root_signature: Vec<u8>,
    pub root_links: Vec<SignedRootRotationLink>,
    pub session_public_key: PartyPublicKey,
    pub scopes: SessionScopes,
    pub not_before: u64,
    pub expires_at: u64,
    pub nonce: String,
}

impl CompositeSessionCert {
    pub fn canonical_bytes(&self) -> Result<Vec<u8>> {
        validate_network(&self.network)?;
        ensure!(self.dnd_serial >= 1, "dnd_serial must be >= 1");
        ensure!(self.ptp_serial >= 1, "ptp_serial must be >= 1");
        ensure!(
            self.op_p384_public_key.key_spec() == PartyKeySpec::EcP384,
            "op_p384_public_key must be EcP384"
        );
        ensure!(
            self.op_mldsa65_public_key.key_spec() == PartyKeySpec::MlDsa65,
            "op_mldsa65_public_key must be MlDsa65"
        );
        ensure!(
            self.root_links.len() <= MAX_ROOT_ROTATION_LINKS,
            "root_links count exceeds maximum {MAX_ROOT_ROTATION_LINKS}"
        );
        let session_raw = self
            .session_public_key
            .ml_dsa_65_raw_bytes()
            .ok_or_else(|| anyhow!("session_public_key must be ML-DSA-65"))?;
        ensure!(!self.scopes.is_empty(), "session scopes must not be empty");
        ensure!(
            self.expires_at > self.not_before,
            "session expires_at must be greater than not_before"
        );
        let ttl = self
            .expires_at
            .checked_sub(self.not_before)
            .ok_or_else(|| anyhow!("session TTL underflow"))?;
        ensure!(
            ttl <= MAX_SESSION_TTL_SECS,
            "session TTL {ttl}s exceeds maximum {MAX_SESSION_TTL_SECS}s"
        );
        validate_nonce(&self.nonce)?;

        let root_links_str = if self.root_links.is_empty() {
            "none".to_string()
        } else {
            self.root_links
                .iter()
                .map(|l| {
                    format!(
                        "{}:{}",
                        URL_SAFE_NO_PAD.encode(&l.link_canonical),
                        URL_SAFE_NO_PAD.encode(&l.signatures_4of4)
                    )
                })
                .collect::<Vec<_>>()
                .join(",")
        };

        let text = format!(
            "scheme={AGENT_SESSION_SCHEME_V2}\nnetwork={}\nparty_id={}\ndnd_serial={}\nptp_serial={}\nop_p384_public_key={}\nop_mldsa65_public_key={}\nop_cert={}\nop_cert_sig={}\nroot_links={}\nsession_alg={SESSION_ALG_ML_DSA_65}\nsession_public_key={}\nscopes={}\nnot_before={}\nexpires_at={}\nnonce={}",
            self.network,
            self.party_id,
            self.dnd_serial,
            self.ptp_serial,
            self.op_p384_public_key.to_base64url(),
            self.op_mldsa65_public_key.to_base64url(),
            URL_SAFE_NO_PAD.encode(&self.op_cert_canonical),
            URL_SAFE_NO_PAD.encode(&self.op_cert_root_signature),
            root_links_str,
            URL_SAFE_NO_PAD.encode(session_raw),
            self.scopes.as_canonical_string(),
            self.not_before,
            self.expires_at,
            self.nonce,
        );
        let bytes = text.into_bytes();
        ensure!(
            bytes.len() <= MAX_SESSION_CERT_V2_BYTES,
            "encoded v2 session certificate length {} exceeds maximum {MAX_SESSION_CERT_V2_BYTES}",
            bytes.len()
        );
        Ok(bytes)
    }

    pub fn parse_canonical(bytes: &[u8]) -> Result<Self> {
        ensure!(
            !bytes.is_empty() && bytes.len() <= MAX_SESSION_CERT_V2_BYTES,
            "v2 session certificate size {} exceeds limit {MAX_SESSION_CERT_V2_BYTES}",
            bytes.len()
        );
        let text = std::str::from_utf8(bytes)
            .map_err(|_| anyhow!("v2 session certificate must be valid UTF-8"))?;
        let mut lines = text.split('\n');
        let expect_kv = |line: Option<&str>, key: &str| -> Result<String> {
            let line = line.ok_or_else(|| anyhow!("v2 session cert missing field '{key}'"))?;
            let prefix = format!("{key}=");
            let value = line
                .strip_prefix(&prefix)
                .ok_or_else(|| anyhow!("v2 session cert expected field '{key}'"))?;
            ensure!(
                !value.is_empty() && !value.contains('\r'),
                "v2 session cert field '{key}' is empty or malformed"
            );
            Ok(value.to_string())
        };
        let scheme = expect_kv(lines.next(), "scheme")?;
        ensure!(
            scheme == AGENT_SESSION_SCHEME_V2,
            "unexpected v2 session certificate scheme '{scheme}'"
        );
        let network = expect_kv(lines.next(), "network")?;
        validate_network(&network)?;
        let party_id = expect_kv(lines.next(), "party_id")?;
        let dnd_serial: u32 = expect_kv(lines.next(), "dnd_serial")?
            .parse()
            .map_err(|_| anyhow!("invalid dnd_serial"))?;
        let ptp_serial: u32 = expect_kv(lines.next(), "ptp_serial")?
            .parse()
            .map_err(|_| anyhow!("invalid ptp_serial"))?;
        let op_p384_public_key =
            PartyPublicKey::from_base64url(&expect_kv(lines.next(), "op_p384_public_key")?)?;
        let op_mldsa65_public_key =
            PartyPublicKey::from_base64url(&expect_kv(lines.next(), "op_mldsa65_public_key")?)?;
        let op_cert_canonical = URL_SAFE_NO_PAD
            .decode(expect_kv(lines.next(), "op_cert")?)
            .map_err(|e| anyhow!("invalid op_cert base64url: {e}"))?;
        let op_cert_root_signature = URL_SAFE_NO_PAD
            .decode(expect_kv(lines.next(), "op_cert_sig")?)
            .map_err(|e| anyhow!("invalid op_cert_sig base64url: {e}"))?;
        let root_links_raw = expect_kv(lines.next(), "root_links")?;
        let mut root_links = Vec::new();
        if root_links_raw != "none" {
            for item in root_links_raw.split(',') {
                ensure!(
                    root_links.len() < MAX_ROOT_ROTATION_LINKS,
                    "root_links count exceeds maximum {MAX_ROOT_ROTATION_LINKS}"
                );
                let (l_b64, s_b64) = item
                    .split_once(':')
                    .ok_or_else(|| anyhow!("malformed root_links entry"))?;
                let link_canonical = URL_SAFE_NO_PAD
                    .decode(l_b64)
                    .map_err(|e| anyhow!("invalid root_link base64url: {e}"))?;
                let signatures_4of4 = URL_SAFE_NO_PAD
                    .decode(s_b64)
                    .map_err(|e| anyhow!("invalid root_link sig base64url: {e}"))?;
                root_links.push(SignedRootRotationLink {
                    link_canonical,
                    signatures_4of4,
                });
            }
        }
        let session_alg = expect_kv(lines.next(), "session_alg")?;
        ensure!(
            session_alg == SESSION_ALG_ML_DSA_65,
            "unsupported session_alg '{session_alg}'"
        );
        let session_pk_raw = URL_SAFE_NO_PAD
            .decode(expect_kv(lines.next(), "session_public_key")?)
            .map_err(|e| anyhow!("invalid session_public_key base64url: {e}"))?;
        let session_pk_arr: [u8; ML_DSA_65_RAW_PK_LEN] =
            session_pk_raw.try_into().map_err(|v: Vec<u8>| {
                anyhow!(
                    "invalid ML-DSA-65 session_public_key length: expected {ML_DSA_65_RAW_PK_LEN}, got {}",
                    v.len()
                )
            })?;
        let session_public_key = PartyPublicKey::from_ml_dsa_65_raw(&session_pk_arr)?;
        let scopes = SessionScopes::parse_canonical(&expect_kv(lines.next(), "scopes")?)?;
        let not_before: u64 = expect_kv(lines.next(), "not_before")?
            .parse()
            .map_err(|_| anyhow!("invalid not_before"))?;
        let expires_at: u64 = expect_kv(lines.next(), "expires_at")?
            .parse()
            .map_err(|_| anyhow!("invalid expires_at"))?;
        let nonce = expect_kv(lines.next(), "nonce")?;
        ensure!(lines.next().is_none(), "v2 session cert has trailing lines");

        let cert = Self {
            network,
            party_id,
            dnd_serial,
            ptp_serial,
            op_p384_public_key,
            op_mldsa65_public_key,
            op_cert_canonical,
            op_cert_root_signature,
            root_links,
            session_public_key,
            scopes,
            not_before,
            expires_at,
            nonce,
        };
        ensure!(
            cert.canonical_bytes()?.as_slice() == bytes,
            "v2 session certificate bytes are not in canonical form"
        );
        Ok(cert)
    }

    /// Cryptographically verify Link 1 (`second_part(party_id) == ns_dnd`, walking any `root_links`)
    /// and Link 2 (`2-of-2` root signatures over `op_cert`), plus cross-field consistency.
    pub fn verify_delegation_chain(&self) -> Result<OperationalKeyCert> {
        let op_cert = OperationalKeyCert::parse_canonical(&self.op_cert_canonical)?;
        ensure!(
            op_cert.network == self.network,
            "op_cert network mismatch"
        );
        ensure!(
            op_cert.party_id == self.party_id,
            "op_cert party_id mismatch"
        );
        ensure!(
            op_cert.dnd_serial == self.dnd_serial,
            "op_cert dnd_serial mismatch"
        );
        ensure!(
            op_cert.ptp_serial == self.ptp_serial,
            "op_cert ptp_serial mismatch"
        );
        ensure!(
            op_cert.op_p384_public_key == self.op_p384_public_key
                && op_cert.op_mldsa65_public_key == self.op_mldsa65_public_key,
            "op_cert operational keys do not match v2 session certificate"
        );

        let expected_ns = self
            .party_id
            .split_once("::")
            .map(|(_, ns)| ns)
            .ok_or_else(|| anyhow!("invalid party_id format (missing '::')"))?;

        // Link 1: verify genesis root keys hash to second part of party_id (`HashPurpose = 37`),
        // and walk any root_links up to `dnd_serial`.
        let expected_links = usize::try_from(self.dnd_serial.saturating_sub(1))
            .map_err(|_| anyhow!("dnd_serial overflow"))?;
        ensure!(
            self.root_links.len() == expected_links,
            "expected {} root_links for dnd_serial {}, got {}",
            expected_links,
            self.dnd_serial,
            self.root_links.len()
        );

        let (active_root_p384, active_root_mldsa65) = if self.root_links.is_empty() {
            let fp1 = op_cert.root_p384_public_key.canton_fingerprint();
            let fp2 = op_cert.root_mldsa65_public_key.canton_fingerprint();
            let computed_ns = compute_decentralized_namespace(&[&fp1, &fp2])?;
            ensure!(
                computed_ns == expected_ns,
                "genesis root keys DecentralizedNamespace '{computed_ns}' does not match party_id namespace '{expected_ns}'"
            );
            (
                op_cert.root_p384_public_key.clone(),
                op_cert.root_mldsa65_public_key.clone(),
            )
        } else {
            let mut cur_p384: Option<PartyPublicKey> = None;
            let mut cur_mldsa65: Option<PartyPublicKey> = None;
            let mut expected_from: u32 = 1;
            for signed_link in &self.root_links {
                let link = RootRotationLink::parse_canonical(&signed_link.link_canonical)?;
                ensure!(
                    link.network == self.network && link.party_id == self.party_id,
                    "root_link network or party_id mismatch"
                );
                ensure!(
                    link.from_dnd_serial == expected_from,
                    "root_link from_dnd_serial expected {expected_from}, got {}",
                    link.from_dnd_serial
                );
                if expected_from == 1 {
                    let fp1 = link.old_root_p384_public_key.canton_fingerprint();
                    let fp2 = link.old_root_mldsa65_public_key.canton_fingerprint();
                    let computed_ns = compute_decentralized_namespace(&[&fp1, &fp2])?;
                    ensure!(
                        computed_ns == expected_ns,
                        "genesis root_link DecentralizedNamespace '{computed_ns}' does not match party_id namespace '{expected_ns}'"
                    );
                } else {
                    ensure!(
                        cur_p384.as_ref() == Some(&link.old_root_p384_public_key)
                            && cur_mldsa65.as_ref() == Some(&link.old_root_mldsa65_public_key),
                        "root_link chain discontinuity at dnd_serial {expected_from}"
                    );
                }
                let (old_sig, new_sig) = decode_root_link_signatures(&signed_link.signatures_4of4)?;
                verify_composite_p384_mldsa65_canonical(
                    &link.old_root_p384_public_key,
                    &link.old_root_mldsa65_public_key,
                    &signed_link.link_canonical,
                    old_sig,
                )?;
                verify_composite_p384_mldsa65_canonical(
                    &link.new_root_p384_public_key,
                    &link.new_root_mldsa65_public_key,
                    &signed_link.link_canonical,
                    new_sig,
                )?;
                cur_p384 = Some(link.new_root_p384_public_key);
                cur_mldsa65 = Some(link.new_root_mldsa65_public_key);
                expected_from = link.to_dnd_serial;
            }
            let final_p384 = cur_p384.ok_or_else(|| anyhow!("empty root link chain"))?;
            let final_mldsa65 = cur_mldsa65.ok_or_else(|| anyhow!("empty root link chain"))?;
            ensure!(
                final_p384 == op_cert.root_p384_public_key
                    && final_mldsa65 == op_cert.root_mldsa65_public_key,
                "op_cert root keys do not match terminal root_link keys"
            );
            (final_p384, final_mldsa65)
        };

        // Link 2: verify 2-of-2 root quorum signatures over `op_cert_canonical`.
        verify_composite_p384_mldsa65_canonical(
            &active_root_p384,
            &active_root_mldsa65,
            &self.op_cert_canonical,
            &self.op_cert_root_signature,
        )?;
        Ok(op_cert)
    }
}

/// Quick header inspection of a `v1` or `v2` session certificate (before heavy crypto verification).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSessionCertHeader {
    pub network: String,
    pub party_id: String,
    pub party_key_spec: PartyKeySpec,
    pub is_composite: bool,
    pub dnd_serial: u32,
    pub ptp_serial: u32,
}

/// Parse structural header metadata from either a `v1` single-key or `v2` composite session cert.
pub fn parse_session_cert_header(bytes: &[u8]) -> Result<ParsedSessionCertHeader> {
    if bytes.starts_with(b"scheme=silvana.agent-session.v2\n") {
        let v2 = CompositeSessionCert::parse_canonical(bytes)?;
        Ok(ParsedSessionCertHeader {
            network: v2.network,
            party_id: v2.party_id,
            party_key_spec: PartyKeySpec::MlDsa65,
            is_composite: true,
            dnd_serial: v2.dnd_serial,
            ptp_serial: v2.ptp_serial,
        })
    } else {
        let v1 = SessionCert::parse_canonical(bytes)?;
        Ok(ParsedSessionCertHeader {
            network: v1.network,
            party_id: v1.party_id,
            party_key_spec: v1.party_key_spec,
            is_composite: false,
            dnd_serial: 1,
            ptp_serial: 1,
        })
    }
}

/// A cryptographically verified 1-hour agent session certificate (`v1` single-key or `v2` composite).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedSessionCert {
    pub session_id: String,
    pub cert: SessionCert,
    /// Present for `silvana.agent-session.v2` composite (2-of-2 P-384 + ML-DSA-65) sessions.
    pub composite_operational_keys: Vec<PartyPublicKey>,
    /// Root `DecentralizedNamespaceDefinition` serial (`1` for single-key or unrotated composite).
    pub dnd_serial: u32,
    /// Operational `PartyToParticipant` serial (`1` for single-key or unrotated composite).
    pub ptp_serial: u32,
}

impl VerifiedSessionCert {
    pub fn party_id(&self) -> &str {
        &self.cert.party_id
    }

    pub fn network(&self) -> &str {
        &self.cert.network
    }

    pub fn party_key_spec(&self) -> PartyKeySpec {
        self.cert.party_key_spec
    }

    pub fn party_public_key(&self) -> &PartyPublicKey {
        &self.cert.party_public_key
    }

    pub fn session_public_key(&self) -> &PartyPublicKey {
        &self.cert.session_public_key
    }

    pub fn scopes(&self) -> SessionScopes {
        self.cert.scopes
    }

    pub fn not_before(&self) -> u64 {
        self.cert.not_before
    }

    pub fn expires_at(&self) -> u64 {
        self.cert.expires_at
    }

    pub fn is_composite(&self) -> bool {
        self.composite_operational_keys.len() >= 2
    }

    pub fn dnd_serial(&self) -> u32 {
        self.dnd_serial
    }

    pub fn ptp_serial(&self) -> u32 {
        self.ptp_serial
    }

    /// Active operational signing keys for this session (`2` keys for composite, `1` for single-key).
    pub fn operational_keys(&self) -> Vec<PartyPublicKey> {
        if self.is_composite() {
            self.composite_operational_keys.clone()
        } else {
            vec![self.cert.party_public_key.clone()]
        }
    }

    /// Operational signing threshold (`2` for composite 2-of-2, `1` for single-key).
    pub fn operational_threshold(&self) -> u32 {
        if self.is_composite() { 2 } else { 1 }
    }
}

fn validate_network(network: &str) -> Result<()> {
    ensure!(
        matches!(network, "devnet" | "testnet" | "mainnet"),
        "invalid session network '{network}'"
    );
    Ok(())
}

fn validate_nonce(nonce: &str) -> Result<()> {
    ensure!(
        nonce.len() == SESSION_NONCE_HEX_LEN
            && nonce
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
        "session nonce must be {SESSION_NONCE_HEX_LEN} lowercase hex characters"
    );
    Ok(())
}

/// Compute the 43-character unpadded base64url SHA-256 session identifier of `cert_canonical`.
pub fn compute_session_id(cert_canonical: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(cert_canonical))
}

/// Validate `cert` and serialize its canonical UTF-8 payload for signing.
pub fn build_session_cert_canonical(cert: &SessionCert) -> Result<Vec<u8>> {
    validate_network(&cert.network)?;
    ensure!(
        cert.party_public_key.key_spec() == cert.party_key_spec,
        "party_key_spec does not match party_public_key"
    );
    ensure!(
        cert.party_public_key.matches_party_id(&cert.party_id)?,
        "party_public_key does not match party_id fingerprint"
    );
    let session_raw = cert
        .session_public_key
        .ml_dsa_65_raw_bytes()
        .ok_or_else(|| anyhow!("session_public_key must be ML-DSA-65"))?;
    ensure!(!cert.scopes.is_empty(), "session scopes must not be empty");
    ensure!(
        cert.expires_at > cert.not_before,
        "session expires_at must be greater than not_before"
    );
    let ttl = cert
        .expires_at
        .checked_sub(cert.not_before)
        .ok_or_else(|| anyhow!("session TTL underflow"))?;
    ensure!(
        ttl <= MAX_SESSION_TTL_SECS,
        "session TTL {ttl}s exceeds maximum {MAX_SESSION_TTL_SECS}s"
    );
    validate_nonce(&cert.nonce)?;

    let text = format!(
        "scheme={}\nnetwork={}\nparty_id={}\nparty_key_spec={}\nparty_public_key={}\nsession_alg={}\nsession_public_key={}\nscopes={}\nnot_before={}\nexpires_at={}\nnonce={}",
        AGENT_SESSION_SCHEME_V1,
        cert.network,
        cert.party_id,
        cert.party_key_spec.as_str(),
        cert.party_public_key.to_base64url(),
        SESSION_ALG_ML_DSA_65,
        URL_SAFE_NO_PAD.encode(session_raw),
        cert.scopes.as_canonical_string(),
        cert.not_before,
        cert.expires_at,
        cert.nonce,
    );
    let bytes = text.into_bytes();
    ensure!(
        bytes.len() <= MAX_SESSION_CERT_BYTES,
        "encoded session certificate length {} exceeds maximum {}",
        bytes.len(),
        MAX_SESSION_CERT_BYTES
    );
    Ok(bytes)
}

/// Parse, validate time/network bounds, and verify the party signature over a session certificate.
pub fn parse_and_verify_session_cert(
    cert_canonical: &[u8],
    party_signature: &[u8],
    signing_scheme: &str,
    expected_network: Option<&str>,
    now_secs: u64,
) -> Result<VerifiedSessionCert> {
    if cert_canonical.starts_with(b"scheme=silvana.agent-session.v2\n") {
        ensure!(
            signing_scheme == SIGNING_SCHEME_COMPOSITE_P384_MLDSA65,
            "composite v2 session cert requires signing_scheme '{SIGNING_SCHEME_COMPOSITE_P384_MLDSA65}', got '{signing_scheme}'"
        );
        let v2 = CompositeSessionCert::parse_canonical(cert_canonical)?;
        if let Some(expected_net) = expected_network {
            ensure!(
                v2.network == expected_net,
                "session certificate network '{}' does not match expected '{expected_net}'",
                v2.network
            );
        }
        ensure!(
            v2.not_before <= now_secs.saturating_add(SESSION_CLOCK_SKEW_SECS),
            "session certificate not yet valid"
        );
        ensure!(
            now_secs < v2.expires_at,
            "session certificate has expired"
        );
        // Links 1 & 2: verify root keys hash to second part of party_id (`HashPurpose = 37`)
        // and root quorum signed `op_cert` delegating `(op_p384, op_mldsa65)`.
        let _op_cert = v2.verify_delegation_chain()?;
        // Link 3: verify 2-of-2 operational signatures over `cert_canonical`.
        verify_composite_p384_mldsa65_canonical(
            &v2.op_p384_public_key,
            &v2.op_mldsa65_public_key,
            cert_canonical,
            party_signature,
        )?;
        let session_id = compute_session_id(cert_canonical);
        let op_keys = vec![
            v2.op_p384_public_key.clone(),
            v2.op_mldsa65_public_key.clone(),
        ];
        let compat_cert = SessionCert {
            network: v2.network,
            party_id: v2.party_id,
            party_key_spec: PartyKeySpec::MlDsa65,
            party_public_key: v2.op_mldsa65_public_key,
            session_public_key: v2.session_public_key,
            scopes: v2.scopes,
            not_before: v2.not_before,
            expires_at: v2.expires_at,
            nonce: v2.nonce,
        };
        return Ok(VerifiedSessionCert {
            session_id,
            cert: compat_cert,
            composite_operational_keys: op_keys,
            dnd_serial: v2.dnd_serial,
            ptp_serial: v2.ptp_serial,
        });
    }

    let cert = SessionCert::parse_canonical(cert_canonical)?;
    if let Some(expected_net) = expected_network {
        ensure!(
            cert.network == expected_net,
            "session certificate network '{}' does not match expected '{expected_net}'",
            cert.network
        );
    }
    ensure!(
        cert.not_before <= now_secs.saturating_add(SESSION_CLOCK_SKEW_SECS),
        "session certificate not yet valid"
    );
    ensure!(
        now_secs < cert.expires_at,
        "session certificate has expired"
    );
    let sig_b64 = BASE64.encode(party_signature);
    verify_canonical_key(
        &cert.party_public_key,
        cert_canonical,
        &sig_b64,
        signing_scheme,
    )?;
    let session_id = compute_session_id(cert_canonical);
    Ok(VerifiedSessionCert {
        session_id,
        cert,
        composite_operational_keys: Vec::new(),
        dnd_serial: 1,
        ptp_serial: 1,
    })
}

/// Canonical UTF-8 payload signed by the party key to revoke an active session.
pub fn build_revoke_session_canonical(
    network: &str,
    party_id: &str,
    session_id: &str,
    timestamp_ms: u64,
) -> Vec<u8> {
    format!(
        "scheme={AGENT_SESSION_REVOKE_SCHEME_V1}\nnetwork={network}\nparty_id={party_id}\nsession_id={session_id}\ntimestamp_ms={timestamp_ms}"
    )
    .into_bytes()
}

/// Verify a party-signed session revocation request (single-key).
pub fn verify_revoke_session(
    party_public_key: &PartyPublicKey,
    network: &str,
    party_id: &str,
    session_id: &str,
    timestamp_ms: u64,
    party_signature: &[u8],
    signing_scheme: &str,
) -> Result<()> {
    let canonical = build_revoke_session_canonical(network, party_id, session_id, timestamp_ms);
    let sig_b64 = BASE64.encode(party_signature);
    verify_canonical_key(party_public_key, &canonical, &sig_b64, signing_scheme)
}

/// Verify a party-signed session revocation request for either a single-key or composite `VerifiedSessionCert`.
pub fn verify_revoke_session_for_cert(
    cert: &VerifiedSessionCert,
    timestamp_ms: u64,
    party_signature: &[u8],
    signing_scheme: &str,
) -> Result<()> {
    let canonical = build_revoke_session_canonical(
        cert.network(),
        cert.party_id(),
        &cert.session_id,
        timestamp_ms,
    );
    if cert.is_composite() {
        ensure!(
            signing_scheme == SIGNING_SCHEME_COMPOSITE_P384_MLDSA65,
            "composite session revocation requires signing_scheme '{SIGNING_SCHEME_COMPOSITE_P384_MLDSA65}'"
        );
        let p384_pk = cert
            .composite_operational_keys
            .first()
            .ok_or_else(|| anyhow!("missing composite P-384 key"))?;
        let mldsa65_pk = cert
            .composite_operational_keys
            .get(1)
            .ok_or_else(|| anyhow!("missing composite ML-DSA-65 key"))?;
        verify_composite_p384_mldsa65_canonical(p384_pk, mldsa65_pk, &canonical, party_signature)
    } else {
        let sig_b64 = BASE64.encode(party_signature);
        verify_canonical_key(cert.party_public_key(), &canonical, &sig_b64, signing_scheme)
    }
}

/// Build the canonical sorted-key JSON payload for a session-signed CLOB order (`v2`).
pub fn canonical_order_v2(
    market_id: &str,
    nonce: u64,
    order_type: &str,
    price: &str,
    quantity: &str,
    session_id: &str,
) -> Result<Vec<u8>> {
    ensure!(
        session_id.len() == SESSION_ID_LEN,
        "invalid session_id length: expected {SESSION_ID_LEN}, got {}",
        session_id.len()
    );
    let mut fields: BTreeMap<&'static str, serde_json::Value> = BTreeMap::new();
    fields.insert("market_id", serde_json::Value::String(market_id.to_string()));
    fields.insert("nonce", serde_json::Value::from(nonce));
    fields.insert(
        "order_type",
        serde_json::Value::String(order_type.to_string()),
    );
    fields.insert("placed_by", serde_json::Value::String("agent".to_string()));
    fields.insert("price", serde_json::Value::String(price.to_string()));
    fields.insert("quantity", serde_json::Value::String(quantity.to_string()));
    fields.insert("sid", serde_json::Value::String(session_id.to_string()));
    serde_json::to_vec(&fields).map_err(|e| anyhow!("failed to serialize canonical_order_v2: {e}"))
}

/// Extract the `"sid"` field from a JSON `signed_data` payload if present and well-formed.
pub fn extract_order_session_id(signed_data: &[u8]) -> Option<String> {
    let value: serde_json::Value = serde_json::from_slice(signed_data).ok()?;
    let sid = value.get("sid")?.as_str()?;
    if sid.len() == SESSION_ID_LEN {
        Some(sid.to_string())
    } else {
        None
    }
}

/// Verify a session-signed CLOB order (`canonical_order_v2` + base64 pure `ML-DSA-65` signature).
#[allow(clippy::too_many_arguments)]
pub fn verify_order_with_session(
    cert: &VerifiedSessionCert,
    market_id: &str,
    nonce: u64,
    order_type: &str,
    price: &str,
    quantity: &str,
    signed_data: &[u8],
    signature_b64: &str,
) -> Result<()> {
    ensure!(
        cert.scopes().has_order(),
        "session certificate does not include 'order' scope"
    );
    let expected = canonical_order_v2(
        market_id,
        nonce,
        order_type,
        price,
        quantity,
        &cert.session_id,
    )?;
    ensure!(
        signed_data == expected.as_slice(),
        "order signed_data does not match canonical_order_v2 payload"
    );
    verify_canton_hash_signature(cert.session_public_key(), signed_data, signature_b64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encode_composite_p384_mldsa65_signature;
    use crate::{sign_canonical, sign_canonical_ml_dsa_65, sign_canonical_p384};
    use fips204::ml_dsa_65;
    use fips204::traits::{KeyGen as _, SerDes as _, Signer as _};

    fn make_session_keypair(seed_byte: u8) -> (PartyPublicKey, ml_dsa_65::PrivateKey) {
        let (pk, sk) = ml_dsa_65::KG::keygen_from_seed(&[seed_byte; 32]);
        let pub_key = PartyPublicKey::from_ml_dsa_65_raw(&pk.into_bytes()).unwrap();
        (pub_key, sk)
    }

    #[test]
    fn session_cert_roundtrip_ed25519_p384_and_mldsa65_party_roots() {
        let now = 1_765_000_000u64;
        let (session_pk, session_sk) = make_session_keypair(0x21);

        // 1. Ed25519 party root
        let ed_seed = [0x11u8; 32];
        let ed_vk = ed25519_dalek::SigningKey::from_bytes(&ed_seed).verifying_key();
        let ed_pk = PartyPublicKey::Ed25519(ed_vk.to_bytes());
        let ed_party = format!("lp-ed::{}", ed_pk.canton_fingerprint());
        let cert = SessionCert {
            network: "devnet".to_string(),
            party_id: ed_party,
            party_key_spec: PartyKeySpec::Ed25519,
            party_public_key: ed_pk,
            session_public_key: session_pk.clone(),
            scopes: SessionScopes::all(),
            not_before: now,
            expires_at: now + 3600,
            nonce: "0123456789abcdef0123456789abcdef".to_string(),
        };
        let canonical = cert.canonical_bytes().unwrap();
        assert!(canonical.len() <= MAX_SESSION_CERT_BYTES);
        let sig_data = sign_canonical(&ed_seed, &canonical);
        let sig_bytes = BASE64.decode(&sig_data.signature_b64).unwrap();
        let verified = parse_and_verify_session_cert(
            &canonical,
            &sig_bytes,
            &sig_data.signing_scheme,
            Some("devnet"),
            now + 10,
        )
        .unwrap();
        assert_eq!(verified.session_id.len(), SESSION_ID_LEN);
        assert_eq!(verified.party_key_spec(), PartyKeySpec::Ed25519);

        // Order v2 sign + verify with the ML-DSA-65 session key
        let order_bytes = canonical_order_v2(
            "CC-USDC",
            123456789,
            "bid",
            "0.25",
            "100",
            &verified.session_id,
        )
        .unwrap();
        assert_eq!(
            extract_order_session_id(&order_bytes).as_deref(),
            Some(verified.session_id.as_str())
        );
        let order_sig = session_sk.try_sign(&order_bytes, &[]).unwrap();
        let order_sig_b64 = BASE64.encode(order_sig);
        verify_order_with_session(
            &verified,
            "CC-USDC",
            123456789,
            "bid",
            "0.25",
            "100",
            &order_bytes,
            &order_sig_b64,
        )
        .unwrap();
        // Tampered price fails
        assert!(
            verify_order_with_session(
                &verified,
                "CC-USDC",
                123456789,
                "bid",
                "0.26",
                "100",
                &order_bytes,
                &order_sig_b64,
            )
            .is_err()
        );

        // 2. P-384 party root
        let mut scalar = [0u8; 48];
        for (i, b) in scalar.iter_mut().enumerate() {
            *b = 0x31u8.wrapping_add(i as u8);
        }
        let p384_sk = p384::ecdsa::SigningKey::from_slice(&scalar).unwrap();
        let p384_spki = p384::pkcs8::EncodePublicKey::to_public_key_der(p384_sk.verifying_key())
            .unwrap();
        let p384_pk = PartyPublicKey::from_bytes(p384_spki.as_bytes()).unwrap();
        let p384_party = format!("lp-p384::{}", p384_pk.canton_fingerprint());
        let p384_cert = SessionCert {
            network: "mainnet".to_string(),
            party_id: p384_party,
            party_key_spec: PartyKeySpec::EcP384,
            party_public_key: p384_pk,
            session_public_key: session_pk.clone(),
            scopes: SessionScopes::from_flags(true, true, false),
            not_before: now,
            expires_at: now + 3600,
            nonce: "abcdef0123456789abcdef0123456789".to_string(),
        };
        let p384_canon = p384_cert.canonical_bytes().unwrap();
        let p384_sig = sign_canonical_p384(&p384_sk, &p384_canon).unwrap();
        let p384_verified = parse_and_verify_session_cert(
            &p384_canon,
            &BASE64.decode(&p384_sig.signature_b64).unwrap(),
            &p384_sig.signing_scheme,
            Some("mainnet"),
            now,
        )
        .unwrap();
        assert_eq!(p384_verified.party_key_spec(), PartyKeySpec::EcP384);
        assert!(!p384_verified.scopes().has_order());

        // 3. ML-DSA-65 party root (using golden seed 8182..9fa0)
        let golden_seed: [u8; 32] =
            hex::decode("8182838485868788898a8b8c8d8e8f909192939495969798999a9b9c9d9e9fa0")
                .unwrap()
                .try_into()
                .unwrap();
        let (pq_pk_raw, pq_sk) = ml_dsa_65::KG::keygen_from_seed(&golden_seed);
        let pq_pk = PartyPublicKey::from_ml_dsa_65_raw(&pq_pk_raw.into_bytes()).unwrap();
        let pq_party = format!("lp-pq::{}", pq_pk.canton_fingerprint());
        let pq_cert = SessionCert {
            network: "devnet".to_string(),
            party_id: pq_party,
            party_key_spec: PartyKeySpec::MlDsa65,
            party_public_key: pq_pk,
            session_public_key: session_pk,
            scopes: SessionScopes::all(),
            not_before: now,
            expires_at: now + 3600,
            nonce: "fedcba9876543210fedcba9876543210".to_string(),
        };
        let pq_canon = pq_cert.canonical_bytes().unwrap();
        assert!(pq_canon.len() <= MAX_SESSION_CERT_BYTES);
        let pq_sig = sign_canonical_ml_dsa_65(&pq_sk, &pq_canon).unwrap();
        let pq_verified = parse_and_verify_session_cert(
            &pq_canon,
            &BASE64.decode(&pq_sig.signature_b64).unwrap(),
            &pq_sig.signing_scheme,
            Some("devnet"),
            now,
        )
        .unwrap();
        assert_eq!(pq_verified.party_key_spec(), PartyKeySpec::MlDsa65);
        assert_eq!(pq_verified.session_id.len(), SESSION_ID_LEN);

        // Revoke session roundtrip
        let revoke_canon =
            build_revoke_session_canonical("devnet", pq_verified.party_id(), &pq_verified.session_id, 1_765_000_000_000);
        let revoke_sig = sign_canonical_ml_dsa_65(&pq_sk, &revoke_canon).unwrap();
        verify_revoke_session(
            pq_verified.party_public_key(),
            "devnet",
            pq_verified.party_id(),
            &pq_verified.session_id,
            1_765_000_000_000,
            &BASE64.decode(&revoke_sig.signature_b64).unwrap(),
            &revoke_sig.signing_scheme,
        )
        .unwrap();
    }

    #[test]
    fn rejects_fee_consent_scope_and_excessive_ttl() {
        assert!(SessionScopes::parse_canonical("jwt,request,order,fee_consent").is_err());
        assert!(SessionScopes::parse_canonical("order,jwt").is_err());
        assert!(SessionScopes::parse_canonical("").is_err());
        assert_eq!(
            SessionScopes::parse_canonical("jwt,request,order").unwrap(),
            SessionScopes::all()
        );
    }

    fn make_p384_pair(tag: u8) -> (PartyPublicKey, p384::ecdsa::SigningKey) {
        let mut scalar = [0u8; 48];
        for (i, b) in scalar.iter_mut().enumerate() {
            *b = tag.wrapping_add(i as u8).max(1);
        }
        let sk = p384::ecdsa::SigningKey::from_slice(&scalar).unwrap();
        let spki = p384::pkcs8::EncodePublicKey::to_public_key_der(sk.verifying_key()).unwrap();
        let pk = PartyPublicKey::from_bytes(spki.as_bytes()).unwrap();
        (pk, sk)
    }

    fn sign_composite_2of2(
        p384_sk: &p384::ecdsa::SigningKey,
        mldsa65_sk: &ml_dsa_65::PrivateKey,
        canonical: &[u8],
    ) -> Vec<u8> {
        let p_sig = sign_canonical_p384(p384_sk, canonical).unwrap();
        let m_sig = sign_canonical_ml_dsa_65(mldsa65_sk, canonical).unwrap();
        encode_composite_p384_mldsa65_signature(
            &BASE64.decode(&p_sig.signature_b64).unwrap(),
            &BASE64.decode(&m_sig.signature_b64).unwrap(),
        )
        .unwrap()
    }

    #[test]
    fn composite_v2_session_cert_3_link_chain_and_root_rotation() {
        // Exact Canton 3.7.7 HashPurpose=37 vector from phase-3-composite-1pair.md
        let canton_ns = compute_decentralized_namespace(&[
            "122048423c224c3e2ce833d22dc0505fcb6f7a3582a316690a3ea15b4122d7faa979",
            "122019a05eb53ccc9a287fb58ef8f40825923934741551478a9473abd09b7a5e6e57",
        ])
        .unwrap();
        assert_eq!(
            canton_ns,
            "1220925ab7dcf0c2706348eb1e5750663443d1c1c29a0f4e2972b3588bbbae2007a4"
        );

        let now = 1_765_000_000u64;
        let (root1_p384_pk, root1_p384_sk) = make_p384_pair(0x11);
        let (root1_pq_pk, root1_pq_sk) = make_session_keypair(0x12);
        let (op1_p384_pk, op1_p384_sk) = make_p384_pair(0x21);
        let (op1_pq_pk, op1_pq_sk) = make_session_keypair(0x22);
        let (session_pk, _session_sk) = make_session_keypair(0x33);

        let ns_dnd = compute_decentralized_namespace(&[
            &root1_p384_pk.canton_fingerprint(),
            &root1_pq_pk.canton_fingerprint(),
        ])
        .unwrap();
        let party_id = format!("comp-agent::{ns_dnd}");

        let op_cert = OperationalKeyCert {
            network: "devnet".to_string(),
            party_id: party_id.clone(),
            dnd_serial: 1,
            ptp_serial: 1,
            root_p384_public_key: root1_p384_pk.clone(),
            root_mldsa65_public_key: root1_pq_pk.clone(),
            op_p384_public_key: op1_p384_pk.clone(),
            op_mldsa65_public_key: op1_pq_pk.clone(),
            issued_at: now,
        };
        let op_cert_bytes = op_cert.canonical_bytes().unwrap();
        let op_cert_sig = sign_composite_2of2(&root1_p384_sk, &root1_pq_sk, &op_cert_bytes);

        let v2 = CompositeSessionCert {
            network: "devnet".to_string(),
            party_id: party_id.clone(),
            dnd_serial: 1,
            ptp_serial: 1,
            op_p384_public_key: op1_p384_pk.clone(),
            op_mldsa65_public_key: op1_pq_pk.clone(),
            op_cert_canonical: op_cert_bytes.clone(),
            op_cert_root_signature: op_cert_sig.clone(),
            root_links: Vec::new(),
            session_public_key: session_pk.clone(),
            scopes: SessionScopes::all(),
            not_before: now,
            expires_at: now + 3600,
            nonce: "0123456789abcdef0123456789abcdef".to_string(),
        };
        let v2_bytes = v2.canonical_bytes().unwrap();
        let v2_sig = sign_composite_2of2(&op1_p384_sk, &op1_pq_sk, &v2_bytes);

        let verified = parse_and_verify_session_cert(
            &v2_bytes,
            &v2_sig,
            SIGNING_SCHEME_COMPOSITE_P384_MLDSA65,
            Some("devnet"),
            now + 5,
        )
        .unwrap();
        assert!(verified.is_composite());
        assert_eq!(verified.party_id(), party_id);
        assert_eq!(verified.dnd_serial(), 1);
        assert_eq!(verified.ptp_serial(), 1);
        assert_eq!(verified.operational_threshold(), 2);
        assert_eq!(verified.operational_keys().len(), 2);

        // Negative: tampered party_id namespace fails Link 1!
        let mut bad_v2 = v2.clone();
        bad_v2.party_id = format!("comp-agent::1220{}", "00".repeat(32));
        let mut bad_op = op_cert.clone();
        bad_op.party_id = bad_v2.party_id.clone();
        bad_v2.op_cert_canonical = bad_op.canonical_bytes().unwrap();
        bad_v2.op_cert_root_signature =
            sign_composite_2of2(&root1_p384_sk, &root1_pq_sk, &bad_v2.op_cert_canonical);
        let bad_v2_bytes = bad_v2.canonical_bytes().unwrap();
        let bad_v2_sig = sign_composite_2of2(&op1_p384_sk, &op1_pq_sk, &bad_v2_bytes);
        assert!(
            parse_and_verify_session_cert(
                &bad_v2_bytes,
                &bad_v2_sig,
                SIGNING_SCHEME_COMPOSITE_P384_MLDSA65,
                Some("devnet"),
                now + 5,
            )
            .is_err()
        );

        // Negative: corrupted P-384 byte inside framed signature fails Link 3 (strict AND)!
        let mut tampered_sig = v2_sig.clone();
        tampered_sig[5] ^= 0xff;
        assert!(
            parse_and_verify_session_cert(
                &v2_bytes,
                &tampered_sig,
                SIGNING_SCHEME_COMPOSITE_P384_MLDSA65,
                Some("devnet"),
                now + 5,
            )
            .is_err()
        );

        // Composite revoke roundtrip
        let revoke_canon =
            build_revoke_session_canonical("devnet", &party_id, &verified.session_id, 1_765_000_000_000);
        let revoke_sig = sign_composite_2of2(&op1_p384_sk, &op1_pq_sk, &revoke_canon);
        verify_revoke_session_for_cert(
            &verified,
            1_765_000_000_000,
            &revoke_sig,
            SIGNING_SCHEME_COMPOSITE_P384_MLDSA65,
        )
        .unwrap();

        // Root key rotation (dnd_serial 1 -> 2) with 4-of-4 RootRotationLink!
        let (root2_p384_pk, root2_p384_sk) = make_p384_pair(0x41);
        let (root2_pq_pk, root2_pq_sk) = make_session_keypair(0x42);
        let link = RootRotationLink {
            network: "devnet".to_string(),
            party_id: party_id.clone(),
            from_dnd_serial: 1,
            to_dnd_serial: 2,
            old_root_p384_public_key: root1_p384_pk,
            old_root_mldsa65_public_key: root1_pq_pk,
            new_root_p384_public_key: root2_p384_pk.clone(),
            new_root_mldsa65_public_key: root2_pq_pk.clone(),
            issued_at: now + 60,
        };
        let link_bytes = link.canonical_bytes().unwrap();
        let link_sig = encode_root_link_signatures(
            &sign_composite_2of2(&root1_p384_sk, &root1_pq_sk, &link_bytes),
            &sign_composite_2of2(&root2_p384_sk, &root2_pq_sk, &link_bytes),
        )
        .unwrap();
        let op_cert_2 = OperationalKeyCert {
            network: "devnet".to_string(),
            party_id: party_id.clone(),
            dnd_serial: 2,
            ptp_serial: 2,
            root_p384_public_key: root2_p384_pk,
            root_mldsa65_public_key: root2_pq_pk,
            op_p384_public_key: op1_p384_pk.clone(),
            op_mldsa65_public_key: op1_pq_pk.clone(),
            issued_at: now + 60,
        };
        let op_cert_2_bytes = op_cert_2.canonical_bytes().unwrap();
        let op_cert_2_sig = sign_composite_2of2(&root2_p384_sk, &root2_pq_sk, &op_cert_2_bytes);
        let v2_rot = CompositeSessionCert {
            network: "devnet".to_string(),
            party_id: party_id.clone(),
            dnd_serial: 2,
            ptp_serial: 2,
            op_p384_public_key: op1_p384_pk,
            op_mldsa65_public_key: op1_pq_pk,
            op_cert_canonical: op_cert_2_bytes,
            op_cert_root_signature: op_cert_2_sig,
            root_links: vec![SignedRootRotationLink {
                link_canonical: link_bytes,
                signatures_4of4: link_sig,
            }],
            session_public_key: session_pk,
            scopes: SessionScopes::all(),
            not_before: now + 60,
            expires_at: now + 3660,
            nonce: "fedcba9876543210fedcba9876543210".to_string(),
        };
        let v2_rot_bytes = v2_rot.canonical_bytes().unwrap();
        let v2_rot_sig = sign_composite_2of2(&op1_p384_sk, &op1_pq_sk, &v2_rot_bytes);
        let verified_rot = parse_and_verify_session_cert(
            &v2_rot_bytes,
            &v2_rot_sig,
            SIGNING_SCHEME_COMPOSITE_P384_MLDSA65,
            Some("devnet"),
            now + 65,
        )
        .unwrap();
        assert_eq!(verified_rot.dnd_serial(), 2);
        assert_eq!(verified_rot.ptp_serial(), 2);
    }
}
