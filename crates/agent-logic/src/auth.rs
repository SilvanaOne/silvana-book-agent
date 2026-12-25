//! JWT authentication for orderbook agent
//!
//! Self-describing EdDSA (RFC 8037) or ES384 (RFC 7518) tokens for the orderbook and ledger
//! services, signed by the party key, whose public key is in the header's `jwk` field.

use anyhow::{Result, anyhow};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use ed25519_dalek::{SigningKey, Verifier, VerifyingKey};

use crate::secret::{IntoSealedPartyKey, Secret};
use crate::signer::JwtRequest;

/// Generate a self-describing JWT token signed with either an Ed25519 or NIST P-384 party key.
pub fn generate_jwt_for_key(
    party_id: &str,
    role: &str,
    key: &impl IntoSealedPartyKey,
    ttl_secs: u64,
    node_name: Option<&str>,
) -> Result<String> {
    generate_jwt_with_branch_for_key(party_id, role, key, ttl_secs, node_name, None)
}

/// [`generate_jwt_for_key`] plus the RFQ V2 swap-venue BRANCH claim.
pub fn generate_jwt_with_branch_for_key(
    party_id: &str,
    role: &str,
    key: &impl IntoSealedPartyKey,
    ttl_secs: u64,
    node_name: Option<&str>,
    venue_branch: Option<&str>,
) -> Result<String> {
    crate::signer::resolve(key)?.sign_jwt(&JwtRequest {
        sub: party_id,
        role,
        ttl_secs,
        node_name,
        venue_branch,
    })
}

/// Generate a self-describing JWT token signed with an Ed25519 private key.
///
/// The JWT includes the public key in the header's `jwk` field per RFC 8037.
/// Prefer [`generate_jwt_for_key`] for callers that may hold either Ed25519 or P-384 keys.
///
/// # Arguments
/// * `party_id` - The Canton party ID (will be in `sub` claim)
/// * `role` - The party role (trader, operator, etc.)
/// * `private_key_bytes` - The Ed25519 private key as 32 bytes
/// * `ttl_secs` - Time to live in seconds
pub fn generate_jwt(
    party_id: &str,
    role: &str,
    private_key_bytes: &[u8; 32],
    ttl_secs: u64,
    node_name: Option<&str>,
) -> Result<String> {
    generate_jwt_with_branch(party_id, role, private_key_bytes, ttl_secs, node_name, None)
}

/// [`generate_jwt`] plus the RFQ V2 swap-venue BRANCH claim.
///
/// The branch labels this client's V2 traffic
/// Must be a slug `^[a-z0-9][a-z0-9-]{1,19}$` or orderbook-rpc warns and
/// falls back to the default.
pub fn generate_jwt_with_branch(
    party_id: &str,
    role: &str,
    private_key_bytes: &[u8; 32],
    ttl_secs: u64,
    node_name: Option<&str>,
    venue_branch: Option<&str>,
) -> Result<String> {
    // Signed through the signer seam, for callers that hold raw key bytes.
    let mut seed = *private_key_bytes;
    let key = Secret::seal(&mut seed)?;
    generate_jwt_with_branch_for_key(party_id, role, &key, ttl_secs, node_name, venue_branch)
}

/// Is `s` a valid swap-venue slug (`^[a-z0-9][a-z0-9-]{1,19}$`)?
///
/// Mirrors orderbook-rpc's server-side rule. Kept here so a misconfigured
/// branch is caught in the OPERATOR's own logs at startup instead of only in
/// a server-side warn they never read — the server silently falls back to
/// "main", which is precisely the indistinguishable attribution VA13 exists
/// to remove.
pub fn is_valid_venue_branch(s: &str) -> bool {
    let b = s.as_bytes();
    (2..=20).contains(&b.len())
        && b.first().is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

/// Read a venue-branch env var: trimmed, empty treated as unset, and WARNed
/// (then dropped) when it is not a valid slug — a bad value must not be minted
/// into tokens only to be silently discarded server-side.
pub fn venue_branch_from_env(var: &str) -> Option<String> {
    let raw = std::env::var(var).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if !is_valid_venue_branch(trimmed) {
        tracing::warn!(
            "{var}='{raw}' is not a valid venue branch (^[a-z0-9][a-z0-9-]{{1,19}}$) —              ignoring it; this agent's RFQ V2 traffic will be attributed to the server default"
        );
        return None;
    }
    Some(trimmed.to_string())
}

/// Get public key hex string from private key bytes
///
/// Derives the Ed25519 public key from the 32-byte seed and returns it as hex.
pub fn get_public_key_hex(private_key_bytes: &[u8; 32]) -> String {
    let signing_key = SigningKey::from_bytes(private_key_bytes);
    hex::encode(signing_key.verifying_key().as_bytes())
}

/// Extract user ID (sub claim) from a JWT token
pub fn extract_user_id_from_jwt(jwt: &str) -> Result<String> {
    let parts: Vec<&str> = jwt.split('.').collect();
    let [_, payload, _] = parts.as_slice() else {
        return Err(anyhow!(
            "Invalid JWT format: expected 3 parts separated by '.', got {}",
            parts.len()
        ));
    };

    let payload_bytes = URL_SAFE_NO_PAD
        .decode(payload)
        .map_err(|e| anyhow!("Failed to decode JWT payload: {}", e))?;

    let claims: serde_json::Value = serde_json::from_slice(&payload_bytes)
        .map_err(|e| anyhow!("Failed to parse JWT claims: {}", e))?;

    claims
        .get("sub")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| anyhow!("Missing 'sub' claim in JWT"))
}

/// Extract the numeric `exp` claim (unix seconds) from a JWT without verifying it.
pub fn extract_exp_from_jwt(jwt: &str) -> Option<u64> {
    extract_numeric_claim_from_jwt(jwt, "exp")
}

/// Extract the numeric `iat` claim (unix seconds) from a JWT without verifying it.
pub fn extract_iat_from_jwt(jwt: &str) -> Option<u64> {
    extract_numeric_claim_from_jwt(jwt, "iat")
}

fn extract_numeric_claim_from_jwt(jwt: &str, claim: &str) -> Option<u64> {
    let mut parts = jwt.split('.');
    let _header = parts.next()?;
    let payload = parts.next()?;
    let _sig = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let payload_bytes = URL_SAFE_NO_PAD.decode(payload).ok()?;
    let claims: serde_json::Value = serde_json::from_slice(&payload_bytes).ok()?;
    claims.get(claim).and_then(|v| v.as_u64())
}

/// Sign order data with Ed25519, returning base64-encoded signature (tests only;
/// orders are signed through the signer).
#[cfg(test)]
pub(crate) fn sign_order_data(private_key_bytes: &[u8; 32], signed_data: &[u8]) -> String {
    use ed25519_dalek::Signer;
    let signing_key = SigningKey::from_bytes(private_key_bytes);
    let signature = signing_key.sign(signed_data);
    STANDARD.encode(signature.to_bytes())
}

/// Verify order signature using the public key derived from private key bytes
pub fn verify_order_signature(
    private_key_bytes: &[u8; 32],
    signed_data: &[u8],
    signature_b64: &str,
) -> bool {
    let signing_key = SigningKey::from_bytes(private_key_bytes);
    let verifying_key = signing_key.verifying_key();
    verify_order_signature_with_public_key(&verifying_key, signed_data, signature_b64)
}

/// Verify order signature using a public key directly
pub fn verify_order_signature_with_public_key(
    public_key: &VerifyingKey,
    signed_data: &[u8],
    signature_b64: &str,
) -> bool {
    let sig_bytes = match STANDARD.decode(signature_b64) {
        Ok(b) => b,
        Err(_) => return false,
    };
    let sig_array: [u8; 64] = match sig_bytes.try_into() {
        Ok(a) => a,
        Err(_) => return false,
    };
    let signature = ed25519_dalek::Signature::from_bytes(&sig_array);
    public_key.verify(signed_data, &signature).is_ok()
}

/// Verify an order signature under either an Ed25519 or NIST P-384 agent key.
pub fn verify_order_signature_with_agent_key(
    public_key: &agent_control::AgentKey,
    signed_data: &[u8],
    signature_b64: &str,
) -> bool {
    let sig_bytes = match STANDARD.decode(signature_b64) {
        Ok(b) => b,
        Err(_) => return false,
    };
    public_key.verify(signed_data, &sig_bytes).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The P-384 key of the ES384 token test.
    const P384_LABEL: &str = "agent_logic.auth.tests.p384";

    #[test]
    fn test_generate_jwt() {
        let seed = test_keys::seed32("agent_logic.auth.tests.ed25519");
        let jwt = generate_jwt("test_party", "trader", &seed, 3600, None)
            .expect("Failed to generate JWT");

        let parts: Vec<&str> = jwt.split('.').collect();
        assert_eq!(parts.len(), 3);
        let header: serde_json::Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[0]).unwrap()).unwrap();
        let public = SigningKey::from_bytes(&seed).verifying_key();
        assert_eq!(header["alg"], "EdDSA");
        assert_eq!(header["jwk"]["crv"], "Ed25519");
        assert_eq!(header["jwk"]["x"], URL_SAFE_NO_PAD.encode(public.as_bytes()));
        assert_eq!(claims_of(&jwt)["sub"], "test_party");
        assert_eq!(claims_of(&jwt)["role"], "trader");

        // The signature over the first two parts verifies under this key and no other.
        let signed = format!("{}.{}", parts[0], parts[1]);
        let sig: [u8; 64] = URL_SAFE_NO_PAD.decode(parts[2]).unwrap().try_into().unwrap();
        let signature = ed25519_dalek::Signature::from_bytes(&sig);
        public.verify(signed.as_bytes(), &signature).unwrap();
        let other = SigningKey::from_bytes(&test_keys::seed32("agent_logic.auth.tests.other"));
        assert!(other.verifying_key().verify(signed.as_bytes(), &signature).is_err());
    }

    fn claims_of(jwt: &str) -> serde_json::Value {
        let payload = jwt.split('.').nth(1).unwrap();
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).unwrap()).unwrap()
    }

    #[test]
    fn a_maximal_ttl_saturates_the_expiry() {
        let jwt = generate_jwt("p", "trader", &test_keys::seed32("agent_logic.auth.tests.max_ttl"), u64::MAX, None).unwrap();
        assert_eq!(claims_of(&jwt)["exp"], serde_json::json!(u64::MAX));
    }

    #[test]
    fn optional_claims_are_added_and_the_subject_reads_back() {
        let seed = test_keys::seed32("agent_logic.auth.tests.claims");
        let jwt =
            generate_jwt_with_branch("p::1", "trader", &seed, 60, Some("node"), Some("agent")).unwrap();
        let claims = claims_of(&jwt);
        assert_eq!(claims["node_name"], "node");
        assert_eq!(claims["venue_branch"], "agent");
        assert_eq!(extract_user_id_from_jwt(&jwt).unwrap(), "p::1");
        let blank = generate_jwt_with_branch("p", "trader", &seed, 60, None, Some("")).unwrap();
        assert!(claims_of(&blank).get("venue_branch").is_none());
        for bad in ["", "a.b", "a.b.c.d"] {
            assert!(extract_user_id_from_jwt(bad).unwrap_err().to_string().contains("expected 3 parts"));
        }
    }

    #[test]
    fn test_generate_jwt_for_p384_key() {
        let mut scalar = test_keys::p384::scalar(P384_LABEL);
        let sealed = crate::secret::SealedPartyKey::seal_p384(&mut scalar).unwrap();
        let jwt = generate_jwt_with_branch_for_key(
            "p384::1220deadbeef",
            "trader",
            &sealed,
            300,
            Some("node-1"),
            Some("agent"),
        )
        .unwrap();
        let parts: Vec<&str> = jwt.split('.').collect();
        assert_eq!(parts.len(), 3);
        let header: serde_json::Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[0]).unwrap()).unwrap();
        assert_eq!(header["alg"], "ES384");
        assert_eq!(header["jwk"]["kty"], "EC");
        assert_eq!(header["jwk"]["crv"], "P-384");
        let sig = URL_SAFE_NO_PAD.decode(parts[2]).unwrap();
        assert_eq!(sig.len(), 96);
        use p384::ecdsa::signature::Verifier as _;
        let signed = format!("{}.{}", parts[0], parts[1]);
        let p384_sig = p384::ecdsa::Signature::from_slice(&sig).unwrap();
        test_keys::p384::signing_key(P384_LABEL).verifying_key().verify(signed.as_bytes(), &p384_sig).unwrap();
        let claims = claims_of(&jwt);
        assert_eq!(claims["sub"], "p384::1220deadbeef");
        assert_eq!(claims["node_name"], "node-1");
        assert_eq!(claims["venue_branch"], "agent");
    }

    /// VA13: the client-side slug rule must match the server's, so a bad
    /// value is caught in the operator's own logs rather than silently
    /// degrading attribution to "main".
    #[test]
    fn test_is_valid_venue_branch() {
        for ok in ["agent", "rfqv2-agent", "main", "site", "a1", "abcdefghijklmnopqrst"] {
            assert!(is_valid_venue_branch(ok), "{ok} should be valid");
        }
        for bad in [
            "",
            "a",                       // too short
            "abcdefghijklmnopqrstu",   // 21 chars
            "agent ",                  // trailing space (the .env trap)
            "cloud_agent",             // underscore
            "Agent",                   // uppercase
            "-agent",                  // leading dash
        ] {
            assert!(!is_valid_venue_branch(bad), "{bad:?} should be invalid");
        }
    }
}
