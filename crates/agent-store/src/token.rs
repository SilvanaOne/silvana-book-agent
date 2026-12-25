//! The signer token: an ML-DSA-65 JWT that names an LP and the host role allowed to present it.
//! A network's offline seed signs them; a ring pins the SHA-256 of each seed's public key.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use anyhow::{Result, anyhow, bail, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use fips204::ml_dsa_65;
use fips204::traits::{KeyGen as _, SerDes as _, Signer as _, Verifier as _};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

/// The networks a token may name.
const NETWORKS: [&str; 3] = ["devnet", "testnet", "mainnet"];

/// The `role` claim of every LP token.
pub const ROLE: &str = "lp-signer";
/// The longest a token may live, as canton-agent's service tokens.
pub const MAX_TTL_DAYS: u64 = 400;
pub const MAX_TTL_SECS: u64 = MAX_TTL_DAYS * 86_400;
/// How long a token lives unless the admin asks for less.
pub const DEFAULT_TTL_DAYS: u64 = 365;
/// Tokens this close to their expiry are reported, so they are renewed in time.
pub const RENEW_WITHIN_SECS: u64 = 30 * 86_400;
/// The longest token read; a token is about 8.2 KB, its public key included.
pub const MAX_TOKEN_BYTES: usize = 12 * 1024;
/// The most entries a revocation list may hold.
pub const MAX_REVOKED: usize = 1024;
/// How far ahead of the reader's clock a token may have been issued.
pub const CLOCK_SKEW_SECS: u64 = 60;

/// The rings tokens are checked against: `<ring>=<base64url SHA-256 of its public key>`,
/// comma-separated.
pub const RING_ENV: &str = "LP_TOKEN_MLDSA65_PUBLIC_KEYS";
/// Revoked tokens, by key id `<ring>.<token>`.
pub const REVOKED_KIDS_ENV: &str = "LP_TOKEN_REVOKED_KIDS";
/// LPs whose every token is revoked.
pub const REVOKED_SUBS_ENV: &str = "LP_TOKEN_REVOKED_SUBS";

const ALG: &str = "ML-DSA-65";
const TYP: &str = "JWT";

/// The audience of a network's tokens.
pub fn audience(network: &str) -> String {
    format!("signing-service.{network}")
}

fn numbered(name: &str, prefix: &str) -> bool {
    name.strip_prefix(prefix)
        .is_some_and(|n| (2..=4).contains(&n.len()) && n.bytes().all(|b| b.is_ascii_digit()))
}

/// `lp-NN`, with two to four digits.
pub fn is_lp(name: &str) -> bool {
    numbered(name, "lp-")
}

/// `lp-host-NN`, with two to four digits: the instance role of a host that runs LPs.
pub fn is_host_role(name: &str) -> bool {
    numbered(name, "lp-host-")
}

/// 1 to 62 of `[A-Za-z0-9_-]`, so a key id `<ring>.<token>` splits at its first dot.
pub fn is_ring_id(id: &str) -> bool {
    (1..=62).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn is_token_id(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// A key id `<ring>.<token>` of 3 to 64 characters, split.
pub fn split_kid(kid: &str) -> Result<(&str, &str)> {
    let parts = kid.split_once('.').filter(|(ring, token)| is_ring_id(ring) && is_token_id(token));
    match parts {
        Some(parts) if (3..=64).contains(&kid.len()) => Ok(parts),
        _ if kid.len() > 64 => bail!("a key id of {} bytes is not <ring>.<token> of 3 to 64 of [A-Za-z0-9_-]", kid.len()),
        _ => bail!("{kid:?} is not a key id <ring>.<token> of 3 to 64 of [A-Za-z0-9_-]"),
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    alg: String,
    typ: String,
    kid: String,
    /// The signer's ML-DSA-65 public key, base64url; the ring pins its SHA-256.
    pk: String,
}

/// What a token says.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Claims {
    /// The LP, `lp-NN`.
    pub sub: String,
    pub aud: String,
    pub role: String,
    /// The host role that may present the token, `lp-host-NN`.
    pub hst: String,
    pub iat: u64,
    pub exp: u64,
}

/// One new token's contents.
#[derive(Clone, Debug)]
pub struct Mint<'a> {
    pub ring_id: &'a str,
    pub token_id: &'a str,
    pub lp: &'a str,
    pub host_role: &'a str,
    pub network: &'a str,
    pub issued_at: u64,
    pub ttl_secs: u64,
}

/// Signs a token with the ring's seed.
pub fn mint(seed: &[u8; 32], token: &Mint<'_>) -> Result<String> {
    ensure!(is_ring_id(token.ring_id), "the ring id must be 1 to 62 of [A-Za-z0-9_-]");
    let kid = format!("{}.{}", token.ring_id, token.token_id);
    split_kid(&kid)?;
    ensure!(is_lp(token.lp), "an LP is named lp-NN, with 2 to 4 digits");
    ensure!(is_host_role(token.host_role), "a host role is named lp-host-NN, with 2 to 4 digits");
    ensure!(NETWORKS.contains(&token.network), "the network is one of {NETWORKS:?}");
    ensure!(
        (1..=MAX_TTL_SECS).contains(&token.ttl_secs),
        "a token lives 1 second to {MAX_TTL_DAYS} days"
    );
    let exp = token
        .issued_at
        .checked_add(token.ttl_secs)
        .ok_or_else(|| anyhow!("the expiry overflows"))?;
    let (public_key, private_key) = ml_dsa_65::KG::keygen_from_seed(seed);
    let header = Header {
        alg: ALG.to_owned(),
        typ: TYP.to_owned(),
        kid,
        pk: URL_SAFE_NO_PAD.encode(public_key.into_bytes()),
    };
    let claims = Claims {
        sub: token.lp.to_owned(),
        aud: audience(token.network),
        role: ROLE.to_owned(),
        hst: token.host_role.to_owned(),
        iat: token.issued_at,
        exp,
    };
    let input = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&header)?),
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims)?)
    );
    let signature = private_key
        .try_sign(input.as_bytes(), &[])
        .map_err(|e| anyhow!("ML-DSA-65 signing failed: {e}"))?;
    Ok(format!("{input}.{}", URL_SAFE_NO_PAD.encode(signature)))
}

/// The ring entry `<ring>=<base64url SHA-256 of the public key>` that checks a seed's tokens.
pub fn ring_entry(seed: &[u8; 32], ring_id: &str) -> Result<String> {
    ensure!(is_ring_id(ring_id), "the ring id must be 1 to 62 of [A-Za-z0-9_-]");
    let (public_key, _) = ml_dsa_65::KG::keygen_from_seed(seed);
    Ok(format!("{ring_id}={}", URL_SAFE_NO_PAD.encode(Sha256::digest(public_key.into_bytes()))))
}

/// The SHA-256 of each ring's public key, by ring id.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Ring(BTreeMap<String, [u8; 32]>);

impl fmt::Debug for Ring {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.0.keys()).finish()
    }
}

impl Ring {
    /// `<ring>=<base64url SHA-256 of its public key>`, comma-separated; at least one.
    pub fn parse(raw: &str) -> Result<Self> {
        let mut keys = BTreeMap::new();
        for entry in raw.split(',').map(str::trim).filter(|e| !e.is_empty()) {
            let (id, encoded) = entry
                .split_once('=')
                .ok_or_else(|| anyhow!("a ring entry is <ring>=<base64url SHA-256 of its public key>"))?;
            ensure!(is_ring_id(id), "{id:?} is not a ring id");
            let pin: [u8; 32] = URL_SAFE_NO_PAD
                .decode(encoded.trim())
                .ok()
                .and_then(|bytes| bytes.try_into().ok())
                .ok_or_else(|| anyhow!("ring {id}: not a base64url SHA-256"))?;
            ensure!(keys.insert(id.to_owned(), pin).is_none(), "ring {id} is listed twice");
        }
        ensure!(!keys.is_empty(), "the ring holds no key");
        Ok(Self(keys))
    }

    pub fn ids(&self) -> impl Iterator<Item = &str> {
        self.0.keys().map(String::as_str)
    }
}

/// Tokens refused before their signature is checked: by key id, or every token of an LP.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Revocations {
    kids: BTreeSet<String>,
    subs: BTreeSet<String>,
}

fn revocation_list(raw: &str, what: &str, valid: impl Fn(&str) -> bool) -> Result<BTreeSet<String>> {
    let mut out = BTreeSet::new();
    for item in raw.split(',').map(str::trim).filter(|i| !i.is_empty()) {
        ensure!(valid(item), "{item:?} is not a {what}");
        out.insert(item.to_owned());
    }
    ensure!(out.len() <= MAX_REVOKED, "more than {MAX_REVOKED} revoked {what}s");
    Ok(out)
}

impl Revocations {
    /// Comma-separated key ids and LPs; either may be empty.
    pub fn parse(kids: &str, subs: &str) -> Result<Self> {
        Ok(Self {
            kids: revocation_list(kids, "key id", |kid| split_kid(kid).is_ok())?,
            subs: revocation_list(subs, "LP", is_lp)?,
        })
    }

    pub fn len(&self) -> usize {
        self.kids.len().saturating_add(self.subs.len())
    }

    pub fn is_empty(&self) -> bool {
        self.kids.is_empty() && self.subs.is_empty()
    }
}

/// A token that checked out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Verified {
    pub lp: String,
    pub host_role: String,
    pub kid: String,
    pub expires_at: u64,
}

impl Verified {
    /// Seconds left, when the token is due for renewal.
    pub fn renew_in(&self, now: u64) -> Option<u64> {
        let left = self.expires_at.saturating_sub(now);
        (left <= RENEW_WITHIN_SECS).then_some(left)
    }
}

fn decode_part<T: DeserializeOwned>(part: &str, what: &str) -> Result<T> {
    let bytes = URL_SAFE_NO_PAD
        .decode(part)
        .map_err(|_| anyhow!("the token's {what} is not base64url"))?;
    serde_json::from_slice(&bytes)
        .map_err(|e| anyhow!("the token's {what} does not parse ({:?} at column {})", e.classify(), e.column()))
}

/// A token's key id and claims, read without checking its signature: for a runtime to see that
/// it holds its own LP's token, and for logs. Only [`verify`] decides whether a token is good.
pub fn peek(token: &str) -> Result<(String, Claims)> {
    ensure!(token.len() <= MAX_TOKEN_BYTES, "the token is longer than {MAX_TOKEN_BYTES} bytes");
    let (input, _) = token.rsplit_once('.').ok_or_else(|| anyhow!("the token is not a JWT"))?;
    let (header_part, claims_part) = input.split_once('.').ok_or_else(|| anyhow!("the token is not a JWT"))?;
    let header: Header = decode_part(header_part, "header")?;
    let claims: Claims = decode_part(claims_part, "claims")?;
    Ok((header.kid, claims))
}

/// A token's claims once its form is checked, but not its signature, which needs the ring: for an
/// agent to refuse a token that is not of this kind before it sends one.
pub fn shape(token: &str) -> Result<Claims> {
    ensure!(!token.is_empty(), "no token");
    ensure!(token.len() <= MAX_TOKEN_BYTES, "the token is longer than {MAX_TOKEN_BYTES} bytes");
    let (input, signature_part) = token.rsplit_once('.').ok_or_else(|| anyhow!("the token is not a JWT"))?;
    let (header_part, claims_part) = input.split_once('.').ok_or_else(|| anyhow!("the token is not a JWT"))?;
    ensure!(!claims_part.contains('.'), "the token is not a JWT");
    let header: Header = decode_part(header_part, "header")?;
    ensure!(header.alg == ALG && header.typ == TYP, "the token is not an ML-DSA-65 JWT");
    split_kid(&header.kid)?;
    let claims: Claims = decode_part(claims_part, "claims")?;
    ensure!(claims.role == ROLE, "the token is not an LP signer token");
    ensure!(is_lp(&claims.sub), "the token names no LP");
    ensure!(is_host_role(&claims.hst), "the token names no host role");
    ensure!(
        claims.exp > claims.iat && claims.exp.saturating_sub(claims.iat) <= MAX_TTL_SECS,
        "the token's lifetime is not one a token may have"
    );
    let signature = URL_SAFE_NO_PAD.decode(signature_part).ok();
    ensure!(
        signature.is_some_and(|s| s.len() == ml_dsa_65::SIG_LEN),
        "the token's signature is not an ML-DSA-65 signature"
    );
    Ok(claims)
}

/// Checks a token: its shape, revocation, claims and times, then its signature.
pub fn verify(token: &str, ring: &Ring, revoked: &Revocations, audience: &str, now: u64) -> Result<Verified> {
    ensure!(!token.is_empty(), "no token");
    ensure!(token.len() <= MAX_TOKEN_BYTES, "the token is longer than {MAX_TOKEN_BYTES} bytes");
    let (input, signature_part) = token.rsplit_once('.').ok_or_else(|| anyhow!("the token is not a JWT"))?;
    let (header_part, claims_part) = input.split_once('.').ok_or_else(|| anyhow!("the token is not a JWT"))?;
    ensure!(!claims_part.contains('.'), "the token is not a JWT");
    let header: Header = decode_part(header_part, "header")?;
    ensure!(header.alg == ALG && header.typ == TYP, "the token is not an ML-DSA-65 JWT");
    let (ring_id, _) = split_kid(&header.kid)?;
    ensure!(!revoked.kids.contains(&header.kid), "the token {} is revoked", header.kid);
    let claims: Claims = decode_part(claims_part, "claims")?;
    ensure!(claims.role == ROLE, "the token is not an LP signer token");
    ensure!(is_lp(&claims.sub), "the token names no LP");
    ensure!(!revoked.subs.contains(&claims.sub), "the tokens of {} are revoked", claims.sub);
    ensure!(is_host_role(&claims.hst), "the token names no host role");
    ensure!(claims.aud == audience, "the token is not for {audience}");
    ensure!(claims.exp > now, "the token expired");
    ensure!(claims.iat <= now.saturating_add(CLOCK_SKEW_SECS), "the token was issued in the future");
    ensure!(claims.exp.saturating_sub(claims.iat) <= MAX_TTL_SECS, "the token lives too long");
    let pin = ring.0.get(ring_id).ok_or_else(|| anyhow!("the token's ring {ring_id} is unknown"))?;
    let key_bytes: [u8; ml_dsa_65::PK_LEN] = URL_SAFE_NO_PAD
        .decode(&header.pk)
        .ok()
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or_else(|| anyhow!("the token's key is not an ML-DSA-65 public key"))?;
    ensure!(
        Sha256::digest(key_bytes).as_slice() == pin.as_slice(),
        "the token's key is not ring {ring_id}'s"
    );
    let key = ml_dsa_65::PublicKey::try_from_bytes(key_bytes).map_err(|e| anyhow!("the token's key: {e}"))?;
    let signature: [u8; ml_dsa_65::SIG_LEN] = URL_SAFE_NO_PAD
        .decode(signature_part)
        .ok()
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or_else(|| anyhow!("the token's signature is not an ML-DSA-65 signature"))?;
    ensure!(key.verify(input.as_bytes(), &signature, &[]), "the token's signature does not verify");
    Ok(Verified {
        lp: claims.sub,
        host_role: claims.hst,
        kid: header.kid,
        expires_at: claims.exp,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TestRing;

    const NOW: u64 = 1_800_000_000;

    /// The seed of the ring the tests' tokens are signed under.
    fn seed() -> [u8; 32] {
        TestRing::new("devnet_v1").seed()
    }

    /// A seed no ring here pins.
    fn other_seed() -> [u8; 32] {
        TestRing::new("other").seed()
    }

    fn minted(lp: &str, host: &str, network: &str, ttl_secs: u64) -> String {
        mint(
            &seed(),
            &Mint {
                ring_id: "lp-devnet-v1",
                token_id: "lp-01-1",
                lp,
                host_role: host,
                network,
                issued_at: NOW,
                ttl_secs,
            },
        )
        .unwrap()
    }

    fn ring() -> Ring {
        Ring::parse(&ring_entry(&seed(), "lp-devnet-v1").unwrap()).unwrap()
    }

    fn check(token: &str, revoked: &Revocations, now: u64) -> Result<Verified> {
        verify(token, &ring(), revoked, &audience("devnet"), now)
    }

    #[test]
    fn a_minted_token_verifies_and_names_its_lp_and_host() {
        let token = minted("lp-01", "lp-host-01", "devnet", 365 * 86_400);
        assert!(token.len() < MAX_TOKEN_BYTES, "{}", token.len());
        let verified = check(&token, &Revocations::default(), NOW + 10).unwrap();
        assert_eq!(
            verified,
            Verified {
                lp: "lp-01".into(),
                host_role: "lp-host-01".into(),
                kid: "lp-devnet-v1.lp-01-1".into(),
                expires_at: NOW + 365 * 86_400,
            }
        );
        assert_eq!(verified.renew_in(NOW), None);
        assert_eq!(verified.renew_in(NOW + 340 * 86_400), Some(25 * 86_400));
        let (kid, claims) = peek(&token).unwrap();
        assert_eq!((kid.as_str(), claims.sub.as_str(), claims.hst.as_str()), ("lp-devnet-v1.lp-01-1", "lp-01", "lp-host-01"));
        assert!(peek("a.b").is_err());
    }

    #[test]
    fn tokens_are_refused_for_their_claims_times_and_revocations() {
        let token = minted("lp-01", "lp-host-01", "devnet", 86_400);
        let none = Revocations::default();
        assert!(check(&token, &none, NOW + 86_400).is_err(), "expired");
        assert!(check(&token, &none, NOW - 61).is_err(), "issued in the future");
        assert!(check(&token, &none, NOW - 59).is_ok(), "within the skew");
        let mainnet = minted("lp-01", "lp-host-01", "mainnet", 86_400);
        assert!(check(&mainnet, &none, NOW).is_err(), "another audience");
        let by_kid = Revocations::parse("lp-devnet-v1.lp-01-1", "").unwrap();
        assert!(check(&token, &by_kid, NOW).is_err(), "revoked key id");
        let by_sub = Revocations::parse("", "lp-01").unwrap();
        assert!(check(&token, &by_sub, NOW).is_err(), "revoked LP");
        let other = Revocations::parse("lp-devnet-v1.lp-02-1", "lp-02").unwrap();
        assert!(check(&token, &other, NOW).is_ok(), "others' revocations");
        let other_ring = Ring::parse(&ring_entry(&other_seed(), "lp-devnet-v1").unwrap()).unwrap();
        assert!(verify(&token, &other_ring, &none, &audience("devnet"), NOW).is_err(), "another seed");
        let renamed_ring = Ring::parse(&ring_entry(&seed(), "lp-devnet-v2").unwrap()).unwrap();
        assert!(verify(&token, &renamed_ring, &none, &audience("devnet"), NOW).is_err(), "unknown ring");
    }

    #[test]
    fn altered_and_malformed_tokens_are_refused() {
        let token = minted("lp-01", "lp-host-01", "devnet", 86_400);
        let none = Revocations::default();
        let parts: Vec<&str> = token.split('.').collect();
        let forged_claims = Claims {
            sub: "lp-02".into(),
            aud: audience("devnet"),
            role: ROLE.into(),
            hst: "lp-host-01".into(),
            iat: NOW,
            exp: NOW + 86_400,
        };
        let forged = format!(
            "{}.{}.{}",
            parts[0],
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&forged_claims).unwrap()),
            parts[2]
        );
        assert!(check(&forged, &none, NOW).is_err(), "another LP's claims under the signature");
        let unsigned_header = URL_SAFE_NO_PAD.encode(br#"{"alg":"none","typ":"JWT","kid":"lp-devnet-v1.x"}"#);
        let unsigned = format!("{unsigned_header}.{}.{}", parts[1], parts[2]);
        assert!(check(&unsigned, &none, NOW).is_err(), "alg none");
        for bad in ["", "a.b", "a.b.c.d", &format!("{token}x"), &"a".repeat(MAX_TOKEN_BYTES + 1)] {
            assert!(check(bad, &none, NOW).is_err(), "{}", bad.len());
        }
        let service_role = Claims {
            role: "service".into(),
            ..forged_claims
        };
        let input = format!("{}.{}", parts[0], URL_SAFE_NO_PAD.encode(serde_json::to_vec(&service_role).unwrap()));
        let (_, key) = ml_dsa_65::KG::keygen_from_seed(&seed());
        let resigned = format!("{input}.{}", URL_SAFE_NO_PAD.encode(key.try_sign(input.as_bytes(), &[]).unwrap()));
        assert!(check(&resigned, &none, NOW).is_err(), "a service token, even well signed");

        let (own_public, own_private) = ml_dsa_65::KG::keygen_from_seed(&test_keys::seed32("agent_store.token.own_key"));
        let header = Header {
            alg: ALG.into(),
            typ: TYP.into(),
            kid: "lp-devnet-v1.x1".into(),
            pk: URL_SAFE_NO_PAD.encode(own_public.into_bytes()),
        };
        let claims = Claims {
            role: ROLE.into(),
            sub: "lp-01".into(),
            ..service_role
        };
        let input = format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&header).unwrap()),
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).unwrap())
        );
        let own = format!("{input}.{}", URL_SAFE_NO_PAD.encode(own_private.try_sign(input.as_bytes(), &[]).unwrap()));
        let refused = check(&own, &none, NOW).unwrap_err().to_string();
        assert!(refused.contains("not ring lp-devnet-v1's"), "a token that carries a key of its own: {refused}");
    }

    #[test]
    fn minting_checks_its_inputs() {
        let base = Mint {
            ring_id: "lp-devnet-v1",
            token_id: "t1",
            lp: "lp-01",
            host_role: "lp-host-01",
            network: "devnet",
            issued_at: NOW,
            ttl_secs: 86_400,
        };
        assert!(mint(&seed(), &base).is_ok());
        for bad in [
            Mint { ring_id: "a.b", ..base.clone() },
            Mint { token_id: "", ..base.clone() },
            Mint { token_id: &"t".repeat(60), ..base.clone() },
            Mint { lp: "lp-1", ..base.clone() },
            Mint { host_role: "lp-01-signer", ..base.clone() },
            Mint { network: "prod", ..base.clone() },
            Mint { ttl_secs: 0, ..base.clone() },
            Mint { ttl_secs: MAX_TTL_SECS + 1, ..base.clone() },
            Mint { issued_at: u64::MAX, ..base.clone() },
        ] {
            assert!(mint(&seed(), &bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_refused_tokens_own_text_stays_out_of_its_refusal() {
        let token = minted("lp-01", "lp-host-01", "devnet", 86_400);
        let none = Revocations::default();
        let parts: Vec<&str> = token.split('.').collect();
        let claims = |json: String| format!("{}.{}.{}", parts[0], URL_SAFE_NO_PAD.encode(json), parts[2]);
        let other_aud = Claims {
            sub: "lp-01".into(),
            aud: "devnet\nFAKE".into(),
            role: ROLE.into(),
            hst: "lp-host-01".into(),
            iat: NOW,
            exp: NOW + 86_400,
        };
        let header = |kid: &str| {
            let json = format!(r#"{{"alg":"{ALG}","typ":"{TYP}","kid":"{kid}","pk":"x"}}"#);
            format!("{}.{}.{}", URL_SAFE_NO_PAD.encode(json), parts[1], parts[2])
        };
        let unknown = r#"{"sub":"lp-01","aud":"a","role":"r","hst":"h","iat":1,"exp":2,"x\nFAKE":1}"#;
        for bad in [
            claims(serde_json::to_string(&other_aud).unwrap()),
            claims(unknown.to_string()),
            header(&format!("r.{}FAKE", "t".repeat(4000))),
        ] {
            let refused = format!("{:#}", check(&bad, &none, NOW).unwrap_err());
            assert!(!refused.contains("FAKE") && !refused.contains('\n') && refused.len() < 200, "{refused}");
        }
    }

    #[test]
    fn rings_and_revocations_parse_strictly() {
        let entry = ring_entry(&seed(), "lp-devnet-v1").unwrap();
        let two = format!("{entry}, {}", ring_entry(&other_seed(), "lp-devnet-v2").unwrap());
        assert_eq!(Ring::parse(&two).unwrap().ids().collect::<Vec<_>>(), ["lp-devnet-v1", "lp-devnet-v2"]);
        for bad in ["", "lp-devnet-v1", "lp-devnet-v1=AAAA", &format!("{entry},{entry}"), &format!("a.b={}", "A".repeat(2603))] {
            assert!(Ring::parse(bad).is_err(), "{}", bad.len());
        }
        assert_eq!(Revocations::parse(" ", "").unwrap(), Revocations::default());
        assert_eq!(Revocations::parse("r.t1, r.t2", "lp-01").unwrap().len(), 3);
        assert!(Revocations::parse("not-a-kid", "").is_err());
        assert!(Revocations::parse("", "lp-host-01").is_err());
        assert!(is_host_role("lp-host-0001") && !is_host_role("lp-host-1") && !is_host_role("lp-01"));
    }

    #[test]
    fn shape_reads_a_token_without_its_ring() {
        let token = minted("lp-01", "lp-host-01", "devnet", 86_400);
        let claims = shape(&token).unwrap();
        assert_eq!((claims.sub.as_str(), claims.hst.as_str()), ("lp-01", "lp-host-01"));
        assert_eq!(claims.aud, audience("devnet"));
        assert_eq!(claims.exp, NOW + 86_400);
        let parts: Vec<&str> = token.split('.').collect();
        let unsigned_header = URL_SAFE_NO_PAD.encode(br#"{"alg":"none","typ":"JWT","kid":"lp-devnet-v1.x","pk":"AA"}"#);
        let unsigned = format!("{unsigned_header}.{}.{}", parts[1], parts[2]);
        let no_signature = format!("{}.{}.AAAA", parts[0], parts[1]);
        let random = "0123456789abcdef".repeat(4);
        for bad in ["", random.as_str(), "a.b.c", &format!("{token}.x"), &unsigned, &no_signature] {
            assert!(shape(bad).is_err(), "{}", bad.len());
        }
    }

    #[test]
    fn a_test_ring_keeps_its_seed_by_name_and_checks_only_its_own_tokens() {
        let (ring, other) = (TestRing::new("devnet_v1"), TestRing::new("other"));
        assert_eq!(ring.seed(), TestRing::new("devnet_v1").seed());
        assert_ne!(ring.seed(), other.seed());
        assert_eq!(ring.entry("lp-devnet-v1").unwrap(), ring_entry(&seed(), "lp-devnet-v1").unwrap());
        let token = Mint {
            ring_id: "lp-devnet-v1",
            token_id: "t1",
            lp: "lp-01",
            host_role: "lp-host-01",
            network: "devnet",
            issued_at: NOW,
            ttl_secs: 86_400,
        };
        let minted = ring.mint(&token).unwrap();
        let none = Revocations::default();
        assert!(verify(&minted, &ring.ring("lp-devnet-v1").unwrap(), &none, &audience("devnet"), NOW).is_ok());
        assert!(verify(&minted, &other.ring("lp-devnet-v1").unwrap(), &none, &audience("devnet"), NOW).is_err());
    }
}
