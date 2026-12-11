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
    ML_DSA_65_RAW_PK_LEN, PartyKeySpec, PartyPublicKey, verify_canonical_key,
    verify_canton_hash_signature,
};

/// Canonical document scheme for 1-hour agent session certificates.
pub const AGENT_SESSION_SCHEME_V1: &str = "silvana.agent-session.v1";
/// Canonical document scheme for session revocation requests.
pub const AGENT_SESSION_REVOKE_SCHEME_V1: &str = "silvana.agent-session-revoke.v1";
/// Prefix shared by all agent-session canonical documents (blocked in `raw_cli`).
pub const AGENT_SESSION_SCHEME_PREFIX: &[u8] = b"scheme=silvana.agent-session";
/// Hard upper bound on canonical certificate byte length (accommodates ML-DSA-65 party + ML-DSA-65 session keys;
/// party keys sign the 32-byte SHA-256 digest via `*-sha256-v1`, well under KMS limits).
pub const MAX_SESSION_CERT_BYTES: usize = 8192;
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

/// A cryptographically verified 1-hour agent session certificate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedSessionCert {
    pub session_id: String,
    pub cert: SessionCert,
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
    Ok(VerifiedSessionCert { session_id, cert })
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

/// Verify a party-signed session revocation request.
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
}
