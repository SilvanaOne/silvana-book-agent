//! Self-describing JWTs: EdDSA (RFC 8037) for Ed25519 keys or ES384 (RFC 7518) for P-384,
//! with the public key in the header `jwk` (RFC 7515).

use agent_control::{AgentKey, CONTROL_TOKEN_AUDIENCE_PREFIX, HeadRef, Network};
use anyhow::{Context, Result, anyhow, bail, ensure};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use message_signing::PartyPublicKey;

/// The claims of one token.
#[derive(Clone, Copy, Debug)]
pub struct JwtRequest<'a> {
    pub sub: &'a str,
    pub role: &'a str,
    pub ttl_secs: u64,
    pub node_name: Option<&'a str>,
    /// RFQ V2 venue branch; empty is the same as none.
    pub venue_branch: Option<&'a str>,
}

/// Seconds since the Unix epoch.
pub(crate) fn now_secs() -> Result<u64> {
    Ok(std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .context("System time error")?
        .as_secs())
}

/// Longest lifetime of a token for the control services.
pub const CONTROL_TOKEN_MAX_TTL_SECS: u64 = 900;

/// The lifetime of a control-service token: `token_ttl_secs`, at most 900 s.
pub fn control_ttl_secs(token_ttl_secs: u64) -> u64 {
    token_ttl_secs.min(CONTROL_TOKEN_MAX_TTL_SECS)
}

/// The unsigned `header.claims` of a token for `public_key`, issued at `now`.
#[cfg(test)]
pub(crate) fn signing_input(
    public_key: &AgentKey,
    req: &JwtRequest<'_>,
    now: u64,
) -> Result<String> {
    signing_input_with_head(public_key, req, now, None)
}

/// The `aud` of a control-service token on `network`.
pub fn control_audience(network: Network) -> String {
    format!("{CONTROL_TOKEN_AUDIENCE_PREFIX}{}", network.as_str())
}

/// [`signing_input`] carrying `ctl_seq` (integer) and `ctl_head` (hex) when `head` is set.
#[cfg(test)]
pub(crate) fn signing_input_with_head(
    public_key: &AgentKey,
    req: &JwtRequest<'_>,
    now: u64,
    head: Option<&HeadRef>,
) -> Result<String> {
    signing_input_for(public_key, req, now, head, None)
}

/// [`signing_input_with_head`] also carrying `aud` when `audience` is set.
pub(crate) fn signing_input_for(
    public_key: &AgentKey,
    req: &JwtRequest<'_>,
    now: u64,
    head: Option<&HeadRef>,
    audience: Option<&str>,
) -> Result<String> {
    let mut claims = serde_json::json!({
        "sub": req.sub,
        "exp": now.saturating_add(req.ttl_secs),
        "iat": now,
        "role": req.role,
    });
    if let Some(obj) = claims.as_object_mut() {
        if let Some(nn) = req.node_name {
            obj.insert(
                "node_name".to_string(),
                serde_json::Value::String(nn.to_string()),
            );
        }
        if let Some(branch) = req.venue_branch.filter(|b| !b.is_empty()) {
            obj.insert(
                "venue_branch".to_string(),
                serde_json::Value::String(branch.to_string()),
            );
        }
        if let Some(head) = head {
            obj.insert("ctl_seq".to_string(), serde_json::Value::from(head.seq));
            obj.insert(
                "ctl_head".to_string(),
                serde_json::Value::String(head.hash.to_string()),
            );
        }
        if let Some(audience) = audience {
            obj.insert(
                "aud".to_string(),
                serde_json::Value::String(audience.to_string()),
            );
        }
    }
    let header = match public_key {
        AgentKey::Ed25519(raw) => serde_json::json!({
            "typ": "JWT",
            "alg": "EdDSA",
            "jwk": {
                "kty": "OKP",
                "crv": "Ed25519",
                "x": URL_SAFE_NO_PAD.encode(raw)
            }
        }),
        AgentKey::EcP384(spki) => {
            let (x, y) = PartyPublicKey::EcP384(*spki)
                .p384_xy()
                .ok_or_else(|| anyhow!("invalid P-384 SPKI key for JWT header"))?;
            serde_json::json!({
                "typ": "JWT",
                "alg": "ES384",
                "jwk": {
                    "kty": "EC",
                    "crv": "P-384",
                    "x": URL_SAFE_NO_PAD.encode(x),
                    "y": URL_SAFE_NO_PAD.encode(y)
                }
            })
        }
        AgentKey::MlDsa65(spki) => {
            let party_key = PartyPublicKey::MlDsa65(*spki);
            let raw = party_key
                .ml_dsa_65_raw_bytes()
                .ok_or_else(|| anyhow!("invalid ML-DSA-65 SPKI key for JWT header"))?;
            serde_json::json!({
                "typ": "JWT",
                "alg": "ML-DSA-65",
                "jwk": {
                    "kty": "AKP",
                    "alg": "ML-DSA-65",
                    "pub": URL_SAFE_NO_PAD.encode(raw)
                }
            })
        }
        AgentKey::CompositeP384MlDsa65(_) => {
            bail!("composite P-384+ML-DSA-65 parties must authenticate via 1-hour ML-DSA-65 session JWTs (no legacy JWK JWT)")
        }
    };
    let header_json = serde_json::to_string(&header).context("Failed to serialize header")?;
    let claims_json = serde_json::to_string(&claims).context("Failed to serialize claims")?;
    Ok(format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(header_json.as_bytes()),
        URL_SAFE_NO_PAD.encode(claims_json.as_bytes())
    ))
}

/// Unsigned `header.claims` for a 1-hour `ML-DSA-65` delegated session bearer JWT
/// (`header: {"typ":"JWT","alg":"ML-DSA-65","sid":"<session_id>"}`, no `jwk` or `kid`).
pub(crate) fn session_signing_input_for(
    session_id: &str,
    req: &JwtRequest<'_>,
    now: u64,
    expires_at: u64,
    head: Option<&HeadRef>,
    audience: Option<&str>,
) -> Result<String> {
    let mut claims = serde_json::json!({
        "sub": req.sub,
        "exp": expires_at,
        "iat": now,
        "role": req.role,
    });
    if let Some(obj) = claims.as_object_mut() {
        if let Some(nn) = req.node_name {
            obj.insert(
                "node_name".to_string(),
                serde_json::Value::String(nn.to_string()),
            );
        }
        if let Some(branch) = req.venue_branch.filter(|b| !b.is_empty()) {
            obj.insert(
                "venue_branch".to_string(),
                serde_json::Value::String(branch.to_string()),
            );
        }
        if let Some(head) = head {
            obj.insert("ctl_seq".to_string(), serde_json::Value::from(head.seq));
            obj.insert(
                "ctl_head".to_string(),
                serde_json::Value::String(head.hash.to_string()),
            );
        }
        if let Some(audience) = audience {
            obj.insert(
                "aud".to_string(),
                serde_json::Value::String(audience.to_string()),
            );
        }
    }
    let header = serde_json::json!({
        "typ": "JWT",
        "alg": "ML-DSA-65",
        "sid": session_id,
    });
    let header_json = serde_json::to_string(&header).context("Failed to serialize session header")?;
    let claims_json = serde_json::to_string(&claims).context("Failed to serialize session claims")?;
    Ok(format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(header_json.as_bytes()),
        URL_SAFE_NO_PAD.encode(claims_json.as_bytes())
    ))
}

/// Verify that a decoded JWT header matches `public_key` (`EdDSA` for Ed25519, `ES384` for P-384).
pub(crate) fn check_jwt_header(header: &serde_json::Value, public_key: &AgentKey) -> Result<()> {
    let typ_ok = header.get("typ").and_then(|v| v.as_str()) == Some("JWT");
    let key_ok = match public_key {
        AgentKey::Ed25519(raw) => {
            let x = URL_SAFE_NO_PAD.encode(raw);
            header.get("alg").and_then(|v| v.as_str()) == Some("EdDSA")
                && header.pointer("/jwk/x").and_then(|v| v.as_str()) == Some(x.as_str())
        }
        AgentKey::EcP384(spki) => {
            let Some((x_bytes, y_bytes)) = PartyPublicKey::EcP384(*spki).p384_xy() else {
                bail!("signing refused: invalid P-384 key");
            };
            let x = URL_SAFE_NO_PAD.encode(x_bytes);
            let y = URL_SAFE_NO_PAD.encode(y_bytes);
            header.get("alg").and_then(|v| v.as_str()) == Some("ES384")
                && header.pointer("/jwk/kty").and_then(|v| v.as_str()) == Some("EC")
                && header.pointer("/jwk/crv").and_then(|v| v.as_str()) == Some("P-384")
                && header.pointer("/jwk/x").and_then(|v| v.as_str()) == Some(x.as_str())
                && header.pointer("/jwk/y").and_then(|v| v.as_str()) == Some(y.as_str())
        }
        AgentKey::MlDsa65(spki) => {
            let party_key = PartyPublicKey::MlDsa65(*spki);
            let Some(raw) = party_key.ml_dsa_65_raw_bytes() else {
                bail!("signing refused: invalid ML-DSA-65 key");
            };
            let pub_b64 = URL_SAFE_NO_PAD.encode(raw);
            header.get("alg").and_then(|v| v.as_str()) == Some("ML-DSA-65")
                && header.pointer("/jwk/kty").and_then(|v| v.as_str()) == Some("AKP")
                && header.pointer("/jwk/alg").and_then(|v| v.as_str()) == Some("ML-DSA-65")
                && header.pointer("/jwk/pub").and_then(|v| v.as_str()) == Some(pub_b64.as_str())
        }
        AgentKey::CompositeP384MlDsa65(_) => {
            bail!("signing refused: composite parties do not sign legacy JWK JWTs");
        }
    };
    ensure!(typ_ok && key_ok, "signing refused: not a JWT for this key");
    Ok(())
}

fn decode_segment(segment: &[u8]) -> Result<serde_json::Value> {
    let raw = URL_SAFE_NO_PAD
        .decode(segment)
        .map_err(|_| anyhow!("signing refused: not a JWT"))?;
    serde_json::from_slice(&raw).map_err(|_| anyhow!("signing refused: not a JWT"))
}

/// A signing input for `public_key`, naming `sub`, claiming exactly `head`, for the
/// control services of `network` and valid at most [`CONTROL_TOKEN_MAX_TTL_SECS`].
pub(crate) fn check_head_token(
    input: &[u8],
    public_key: &AgentKey,
    sub: &str,
    head: &HeadRef,
    network: Network,
) -> Result<()> {
    let mut parts = input.split(|b| *b == b'.');
    let (Some(header), Some(claims), None) = (parts.next(), parts.next(), parts.next()) else {
        bail!("signing refused: not a JWT");
    };
    let header = decode_segment(header)?;
    check_jwt_header(&header, public_key)?;
    let claims = decode_segment(claims)?;
    ensure!(
        claims.get("sub").and_then(|v| v.as_str()) == Some(sub),
        "signing refused: a head token names only the agent's own party"
    );
    ensure!(
        claims.get("ctl_seq").and_then(|v| v.as_u64()) == Some(head.seq)
            && claims.get("ctl_head").and_then(|v| v.as_str())
                == Some(head.hash.to_string().as_str()),
        "signing refused: the token does not claim the held head"
    );
    ensure!(
        claims.get("aud").and_then(|v| v.as_str()) == Some(control_audience(network).as_str()),
        "signing refused: a head token is only for the control services of {network}"
    );
    let iat = claims.get("iat").and_then(|v| v.as_u64());
    let exp = claims.get("exp").and_then(|v| v.as_u64());
    ensure!(
        matches!((iat, exp), (Some(iat), Some(exp))
            if exp.checked_sub(iat).is_some_and(|ttl| ttl <= CONTROL_TOKEN_MAX_TTL_SECS)),
        "signing refused: a head token lives at most {CONTROL_TOKEN_MAX_TTL_SECS} s"
    );
    Ok(())
}
