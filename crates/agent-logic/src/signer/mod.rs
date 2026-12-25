//! The one place the agent key signs. Every use names a typed intent, and the
//! control guard's rules run before the key is opened.

mod authorize;
mod guard;
mod jwt;
pub mod remote;
pub mod remote_composite;
pub mod root_seed;
pub mod session;
pub mod telemetry;
mod token_cache;

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, anyhow, bail, ensure};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use ed25519_dalek::{Signer, SigningKey};
use message_signing::{MessageSignatureData, PartyKeySpec, PartyPublicKey};
use sha2::{Digest, Sha256};

use agent_control::tx_verifier::{HashCheck, VerificationResult};
use agent_control::{
    AgentKey, AgentSignable, AnyReceipt, HeadClaim, HeadRef, PartyId, PendingEntry, Receipt,
    SignedEntry, verify_party_key,
};

use crate::config::AtomicQuoteKey;
use crate::control_store::{
    CHAIN_ENV, ChainNetwork, ControlEnv, ControlLock, ControlStore, MARKER_ENV,
};
use crate::secret::{IntoSealedPartyKey, SealedPartyKey};

pub use authorize::{Authorization, Refusal, Spend};
pub use guard::{
    ControlGuard, LinkedView, MULTIHASH_SHA256_PREFIX, ONBOARDING_MULTIHASH_LEN, Reload, check_multihash,
};
pub use jwt::{CONTROL_TOKEN_MAX_TTL_SECS, JwtRequest, control_audience, control_ttl_secs};
pub use remote::{RemoteP384Signer, der_p384_to_p1363, p1363_to_der_p384};
pub use remote_composite::{
    RemoteComposite, RemoteKeys, SIGNER_ENDPOINT_ENV, SIGNER_JWT_ENV, SignerEndpoint, SignerLink, SignerMode, SignerRefusal,
    SignerToken, Wire,
};
pub use session::{
    AUTH_MODE_ENV, ActiveSession, AuthMode, OpCertBundle, PersistedRootLink, SessionManager,
    UNKNOWN_AGENT_SESSION_CODE, active_session_for, is_local_expired_session_error,
    is_local_expired_session_status, is_unknown_agent_session_status, load_op_cert_bundle,
    prune_archived_certs, prune_slot_archived_certs, save_op_cert_bundle, sessions_archive_dir,
    slot_network,
};
pub use telemetry::{
    KeyTier, SigningAuditSnapshot, SigningIntentKind, TierSnapshot, log_signing_audit,
    record_signing, signing_audit_snapshot,
};
pub use token_cache::{invalidate_for_key, refresh_margin_secs};

/// What one signature is for.
#[derive(Clone, Copy, Debug)]
pub enum SigningIntent<'a> {
    /// A JWT's `header.claims`.
    Jwt(&'a [u8]),
    /// A request canonical, `msg_type=<kind>\n...`.
    Request(&'a [u8]),
    /// A fee authorization canonical, with the ledger service's signature of a pay-fee schedule.
    FeeConsent {
        canonical: &'a [u8],
        authorization: &'a Authorization,
        consent: &'a FeeConsent<'a>,
        server_signature: Option<&'a [u8]>,
    },
    /// A prepared-transaction hash; a remote signer also needs its context and signs its fee consent.
    Transaction {
        hash: &'a TxHash,
        authorization: &'a Authorization,
        context: Option<&'a TxContext<'a>>,
        fee: Option<&'a FeeConsent<'a>>,
    },
    /// An order's canonical JSON.
    Order(&'a [u8]),
    /// The onboarding multihash.
    OnboardingMultihash(&'a [u8]),
    /// Bytes given to the `sign` command.
    RawCli(&'a [u8]),
    /// A control log entry, signed over its full bytes.
    ControlEntry(&'a AgentSignable),
    /// A receipt the control crate built, over its full bytes.
    Receipt(&'a AgentSignable),
    /// A head claim the control crate built, over its full bytes.
    HeadClaim(&'a AgentSignable),
    /// A 1-hour `ML-DSA-65` session certificate (`scheme=silvana.agent-session.v1`).
    SessionCert(&'a [u8]),
}

impl SigningIntent<'_> {
    /// The bytes signed; requests, fee consents, and session certs sign their SHA-256 (`*-sha256-v1` schemes).
    fn message(&self) -> Cow<'_, [u8]> {
        match self {
            Self::Request(canonical)
            | Self::FeeConsent { canonical, .. }
            | Self::SessionCert(canonical) => Cow::Owned(Sha256::digest(canonical).to_vec()),
            Self::Transaction { hash, .. } => Cow::Borrowed(hash.bytes().as_slice()),
            Self::ControlEntry(signable) | Self::Receipt(signable) | Self::HeadClaim(signable) => {
                Cow::Borrowed(signable.bytes())
            }
            Self::Jwt(bytes)
            | Self::Order(bytes)
            | Self::OnboardingMultihash(bytes)
            | Self::RawCli(bytes) => Cow::Borrowed(bytes),
        }
    }
}

pub use signing_gate::kind::{FeeConsentKind, RequestKind};

/// A prepared-transaction hash to sign: exactly 32 bytes, never all zero, computed locally
/// from the prepared transaction and equal to the ledger service's hash. It is made only from
/// a verification that accepted the transaction with that matching hash
/// ([`TxHash::from_verification`]): a hash the ledger service sends is only compared with it,
/// never signed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TxHash([u8; 32]);

impl TxHash {
    /// The self-computed hash of `verification`, which accepted the transaction with that hash
    /// equal to the ledger service's; any other verification gives nothing to sign.
    pub fn from_verification(verification: &VerificationResult) -> Result<Self> {
        ensure!(
            verification.accepted && verification.refusal.is_none(),
            "signing refused: the transaction was not accepted"
        );
        ensure!(
            verification.hash_check == HashCheck::Match,
            "signing refused: the transaction's own hash does not match the ledger service's"
        );
        non_zero(verification.computed_hash).map(Self)
    }

    /// Any 32 non-zero bytes, for tests of the signing paths only.
    #[cfg(any(test, feature = "testkit"))]
    pub fn for_tests(hash: [u8; 32]) -> Result<Self> {
        non_zero(hash).map(Self)
    }

    pub fn bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

/// What a remote signer rebuilds a transaction from; local keys do not use it.
#[derive(Clone, Copy, Debug)]
pub struct TxContext<'a> {
    pub prepared_transaction: &'a [u8],
    pub hashing_scheme_version: &'a str,
    pub server_hash_b64: &'a str,
    pub expectation_json: &'a str,
    pub own_request: OwnRequestBytes<'a>,
    pub transaction_id: &'a str,
    pub command_id: &'a str,
    /// The ledger service's base64 signatures of its prepare response and of the response's fees.
    pub ledger_signatures: LedgerSignatures<'a>,
}

/// The ledger service's base64 signatures from a prepare response.
#[derive(Clone, Copy, Debug, Default)]
pub struct LedgerSignatures<'a> {
    pub prepare: &'a str,
    pub fees: &'a str,
}

/// The agent's own prepare request, encoded.
#[derive(Clone, Copy, Debug)]
pub enum OwnRequestBytes<'a> {
    Ledger(&'a [u8]),
    Atomic(&'a [u8]),
}

/// The signatures of a transaction and of its fee consent, in the forms the execute request takes.
pub struct SignedTransaction {
    /// A single key's signature; empty for a composite key.
    pub signature: String,
    /// A composite key's two signatures; empty for a single key.
    pub party_signatures: Vec<orderbook_proto::ledger::CantonSignature>,
    pub fee_signatures: Option<Vec<MessageSignatureData>>,
}

fn non_zero(hash: [u8; 32]) -> Result<[u8; 32]> {
    ensure!(
        hash.iter().any(|b| *b != 0),
        "signing refused: a transaction hash must be 32 non-zero bytes"
    );
    Ok(hash)
}

/// A fee schedule the agent consents to, bound to its context.
#[derive(Clone, Copy, Debug)]
pub enum FeeConsent<'a> {
    /// The fees of the prepared transaction `transaction_id`.
    Transaction {
        party_id: &'a str,
        transaction_id: &'a str,
        fees_json: &'a str,
    },
    /// The processing fee of `proposal_id` in the pay-fee session `session_id`.
    PayFee {
        party_id: &'a str,
        session_id: &'a str,
        proposal_id: &'a str,
        fee_type: &'a str,
        fees_json: &'a str,
    },
}

impl<'a> FeeConsent<'a> {
    pub fn canonical(&self) -> Vec<u8> {
        match *self {
            Self::Transaction {
                party_id,
                transaction_id,
                fees_json,
            } => message_signing::canonical_tx_fees_authorization(
                party_id,
                transaction_id,
                fees_json,
            ),
            Self::PayFee {
                party_id,
                session_id,
                proposal_id,
                fee_type,
                fees_json,
            } => message_signing::canonical_pay_fee_authorization(
                party_id,
                session_id,
                proposal_id,
                fee_type,
                fees_json,
            ),
        }
    }

    /// The spend this consent needs authorized.
    pub fn spend(&self) -> Spend<'a> {
        match *self {
            Self::Transaction {
                transaction_id,
                fees_json,
                ..
            } => Spend::FeeConsent {
                key: transaction_id,
                fees_json,
            },
            Self::PayFee {
                session_id,
                fees_json,
                ..
            } => Spend::FeeConsent {
                key: session_id,
                fees_json,
            },
        }
    }
}

/// An order the agent places.
#[derive(Clone, Copy, Debug)]
pub struct OrderToSign<'a> {
    pub market_id: &'a str,
    pub order_type: &'a str,
    pub price: &'a str,
    pub quantity: &'a str,
    pub nonce: u64,
}

/// A signed order: base64 signature over `signed_data`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignedOrder {
    pub signature: String,
    pub signed_data: Vec<u8>,
}

/// Whether an order's signature is this agent's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OrderSignature {
    Valid,
    Invalid,
    /// The record of its session cannot be read now: neither valid nor invalid.
    Unknown,
}

/// What opening the key produced.
struct Opened {
    public_key: AgentKey,
    signature: Option<Vec<u8>>,
    fee_signature: Option<Vec<u8>>,
}

/// A control head the local store holds, as its pending entry or in its log.
#[derive(Clone, Debug)]
struct HeldHead {
    head: HeadRef,
    party: PartyId,
    network: agent_control::Network,
}

/// The rules that run before the key is opened.
#[derive(Clone, Copy)]
enum Rules<'a> {
    /// The control guard's rules for the intent.
    Guard(&'a ControlGuard),
    /// An append token: a short JWT of this key and party claiming exactly a held head.
    HeldHeadToken(&'a ControlGuard, &'a HeldHead),
}

impl Rules<'_> {
    fn check(&self, intent: &SigningIntent<'_>) -> Result<()> {
        match (self, intent) {
            (Self::Guard(guard), _) => guard.check(intent),
            (Self::HeldHeadToken(guard, held), SigningIntent::Jwt(input)) => jwt::check_head_token(
                input,
                &guard.public_key(),
                held.party.as_str(),
                &held.head,
                held.network,
            ),
            (Self::HeldHeadToken(..), _) => bail!("signing refused: a head token is a JWT"),
        }
    }
}

/// Opens the sealed key: the only place the secret is exposed. With an intent, its
/// rules run first and exactly that intent's bytes are signed.
fn use_key(key: &SealedPartyKey, sign: Option<(Rules<'_>, &SigningIntent<'_>)>) -> Result<Opened> {
    if let Some((rules, intent)) = sign {
        rules.check(intent)?;
    }
    match key {
        SealedPartyKey::Ed25519(secret) => {
            let seed = secret.expose()?;
            let signing_key = SigningKey::from_bytes(&seed);
            let signature = sign.map(|(_, intent)| signing_key.sign(&intent.message()).to_bytes().to_vec());
            Ok(Opened {
                public_key: AgentKey::Ed25519(signing_key.verifying_key().to_bytes()),
                signature,
                fee_signature: None,
            })
        }
        SealedPartyKey::EcP384(secret) => {
            use p384::ecdsa::signature::Signer as P384Signer;
            use p384::pkcs8::EncodePublicKey;

            let scalar = secret.expose()?;
            let signing_key = p384::ecdsa::SigningKey::from_slice(scalar.as_slice())
                .map_err(|e| anyhow!("invalid sealed P-384 signing key: {e}"))?;
            let spki = signing_key
                .verifying_key()
                .to_public_key_der()
                .map_err(|e| anyhow!("failed to encode P-384 SPKI public key: {e}"))?;
            let spki_bytes: [u8; message_signing::P384_SPKI_LEN] = spki
                .as_bytes()
                .try_into()
                .map_err(|_| anyhow!("unexpected P-384 SPKI length: {}", spki.as_bytes().len()))?;
            let signature = sign.map(|(_, intent)| {
                let sig: p384::ecdsa::Signature = signing_key.sign(&intent.message());
                match intent {
                    // ES384 JWTs carry the fixed 96-byte R || S form (RFC 7518).
                    SigningIntent::Jwt(_) => sig.to_bytes().to_vec(),
                    // Canton topology/interactive execution, MessageSignature, agent-control, orders, CLI use ASN.1 DER.
                    _ => sig.to_der().as_bytes().to_vec(),
                }
            });
            Ok(Opened {
                public_key: AgentKey::EcP384(spki_bytes),
                signature,
                fee_signature: None,
            })
        }
        SealedPartyKey::MlDsa65Seed(secret) => {
            use fips204::traits::{KeyGen as _, SerDes as _, Signer as _};
            let seed = secret.expose()?;
            let (pk, sk) = fips204::ml_dsa_65::KG::keygen_from_seed(&seed);
            let party_pk = PartyPublicKey::from_ml_dsa_65_raw(&pk.into_bytes())?;
            let PartyPublicKey::MlDsa65(spki_bytes) = party_pk else {
                bail!("unexpected non-ML-DSA-65 public key");
            };
            let signature = match sign {
                Some((_, intent)) => {
                    let sig = sk
                        .try_sign(&intent.message(), &[])
                        .map_err(|e| anyhow!("ML-DSA-65 signing failed: {e}"))?;
                    Some(sig.to_vec())
                }
                None => None,
            };
            Ok(Opened {
                public_key: AgentKey::MlDsa65(spki_bytes),
                signature,
                fee_signature: None,
            })
        }
        SealedPartyKey::MlDsa65Expanded(secret) => {
            use fips204::traits::{SerDes as _, Signer as _};
            let expanded = secret.expose()?;
            let sk = fips204::ml_dsa_65::PrivateKey::try_from_bytes(*expanded)
                .map_err(|e| anyhow!("invalid sealed ML-DSA-65 expanded key: {e}"))?;
            let party_pk =
                PartyPublicKey::from_ml_dsa_65_raw(&sk.get_public_key().into_bytes())?;
            let PartyPublicKey::MlDsa65(spki_bytes) = party_pk else {
                bail!("unexpected non-ML-DSA-65 public key");
            };
            let signature = match sign {
                Some((_, intent)) => {
                    let sig = sk
                        .try_sign(&intent.message(), &[])
                        .map_err(|e| anyhow!("ML-DSA-65 signing failed: {e}"))?;
                    Some(sig.to_vec())
                }
                None => None,
            };
            Ok(Opened {
                public_key: AgentKey::MlDsa65(spki_bytes),
                signature,
                fee_signature: None,
            })
        }
        SealedPartyKey::CompositeP384MlDsa65(comp) => {
            let (op_p384_spki, p384_sig) = sign_p384_secret(
                &comp.op_p384,
                sign.map(|(_, intent)| intent.message()),
            )?;
            let (op_mldsa_spki, mldsa_sig) = sign_mldsa65_sealed(
                &comp.op_mldsa65,
                sign.map(|(_, intent)| intent.message()),
            )?;
            let public_key = AgentKey::composite_p384_mldsa65(
                &comp.root_p384_spki,
                &comp.root_mldsa65_spki,
                &op_p384_spki,
                &op_mldsa_spki,
            )
            .map_err(|e| anyhow!("invalid composite agent public key: {}", e.code_name()))?;
            let signature = match (p384_sig, mldsa_sig) {
                (Some(p384_der), Some(mldsa_bytes)) => {
                    if matches!(sign, Some((_, SigningIntent::Jwt(_)))) {
                        bail!("composite P-384+ML-DSA-65 parties must use 1-hour ML-DSA-65 session JWTs");
                    }
                    let op_sig = message_signing::encode_composite_p384_mldsa65_signature(
                        &p384_der,
                        &mldsa_bytes,
                    )?;
                    // Composite control-log genesis (seq=1) requires dual-quorum
                    // (root 2-of-2 + operational 2-of-2) to prevent a detached operational
                    // key from forging a fresh control log binding.
                    let needs_root_quorum = matches!(
                        sign,
                        Some((_, SigningIntent::ControlEntry(signable)))
                            if remote_composite::is_control_genesis(signable.bytes())
                    );
                    if needs_root_quorum {
                        let root_p384 = comp.root_p384.as_ref().ok_or_else(|| {
                            anyhow!(
                                "composite control-log genesis (seq=1) requires root private keys \
                                 (2-of-2 root + operational); load them via --root-keys-file or keep \
                                 them in .env during initial linking"
                            )
                        })?;
                        let root_mldsa65 = comp.root_mldsa65.as_deref().ok_or_else(|| {
                            anyhow!(
                                "composite control-log genesis (seq=1) requires root ML-DSA-65 private key"
                            )
                        })?;
                        let msg = sign.map(|(_, intent)| intent.message());
                        let (_, r_p384_sig) = sign_p384_secret(root_p384, msg.clone())?;
                        let (_, r_mldsa_sig) = sign_mldsa65_sealed(root_mldsa65, msg)?;
                        let (Some(r_p384_der), Some(r_mldsa_bytes)) = (r_p384_sig, r_mldsa_sig)
                        else {
                            bail!("composite root signing produced incomplete signature pair");
                        };
                        let root_sig = message_signing::encode_composite_p384_mldsa65_signature(
                            &r_p384_der,
                            &r_mldsa_bytes,
                        )?;
                        Some(
                            agent_control::encode_composite_rotation_signature(&root_sig, &op_sig)
                                .map_err(|e| {
                                    anyhow!(
                                        "invalid composite rotation signature: {}",
                                        e.code_name()
                                    )
                                })?,
                        )
                    } else {
                        Some(op_sig)
                    }
                }
                (None, None) => None,
                _ => bail!("composite signing produced incomplete signature pair"),
            };
            Ok(Opened {
                public_key,
                signature,
                fee_signature: None,
            })
        }
        SealedPartyKey::RemoteCompositeP384MlDsa65(remote) => match sign {
            None => Ok(Opened {
                public_key: remote.agent_key()?,
                signature: None,
                fee_signature: None,
            }),
            Some((_, intent)) => {
                let (public_key, signature, fee_signature) = remote.sign_intent(intent)?;
                Ok(Opened {
                    public_key,
                    signature: Some(signature),
                    fee_signature,
                })
            }
        },
    }
}

fn sign_p384_secret(
    secret: &crate::secret::Secret<48>,
    msg: Option<Cow<'_, [u8]>>,
) -> Result<([u8; message_signing::P384_SPKI_LEN], Option<Vec<u8>>)> {
    use p384::ecdsa::signature::Signer as P384Signer;
    use p384::pkcs8::EncodePublicKey;

    let scalar = secret.expose()?;
    let signing_key = p384::ecdsa::SigningKey::from_slice(scalar.as_slice())
        .map_err(|e| anyhow!("invalid sealed P-384 signing key: {e}"))?;
    let spki = signing_key
        .verifying_key()
        .to_public_key_der()
        .map_err(|e| anyhow!("failed to encode P-384 SPKI public key: {e}"))?;
    let spki_bytes: [u8; message_signing::P384_SPKI_LEN] = spki
        .as_bytes()
        .try_into()
        .map_err(|_| anyhow!("unexpected P-384 SPKI length: {}", spki.as_bytes().len()))?;
    let sig = msg.map(|m| {
        let s: p384::ecdsa::Signature = signing_key.sign(&m);
        s.to_der().as_bytes().to_vec()
    });
    Ok((spki_bytes, sig))
}

fn sign_mldsa65_sealed(
    key: &SealedPartyKey,
    msg: Option<Cow<'_, [u8]>>,
) -> Result<([u8; message_signing::ML_DSA_65_SPKI_LEN], Option<Vec<u8>>)> {
    use fips204::traits::{KeyGen as _, SerDes as _, Signer as _};

    match key {
        SealedPartyKey::MlDsa65Seed(secret) => {
            let seed = secret.expose()?;
            let (pk, sk) = fips204::ml_dsa_65::KG::keygen_from_seed(&seed);
            let party_pk = PartyPublicKey::from_ml_dsa_65_raw(&pk.into_bytes())?;
            let PartyPublicKey::MlDsa65(spki_bytes) = party_pk else {
                bail!("unexpected non-ML-DSA-65 public key");
            };
            let sig = match msg {
                Some(m) => {
                    let s = sk
                        .try_sign(&m, &[])
                        .map_err(|e| anyhow!("ML-DSA-65 signing failed: {e}"))?;
                    Some(s.to_vec())
                }
                None => None,
            };
            Ok((spki_bytes, sig))
        }
        SealedPartyKey::MlDsa65Expanded(secret) => {
            let expanded = secret.expose()?;
            let sk = fips204::ml_dsa_65::PrivateKey::try_from_bytes(*expanded)
                .map_err(|e| anyhow!("invalid sealed ML-DSA-65 expanded key: {e}"))?;
            let party_pk =
                PartyPublicKey::from_ml_dsa_65_raw(&sk.get_public_key().into_bytes())?;
            let PartyPublicKey::MlDsa65(spki_bytes) = party_pk else {
                bail!("unexpected non-ML-DSA-65 public key");
            };
            let sig = match msg {
                Some(m) => {
                    let s = sk
                        .try_sign(&m, &[])
                        .map_err(|e| anyhow!("ML-DSA-65 signing failed: {e}"))?;
                    Some(s.to_vec())
                }
                None => None,
            };
            Ok((spki_bytes, sig))
        }
        _ => bail!("expected sealed ML-DSA-65 key inside composite keypair"),
    }
}

const MAX_CONCURRENT_REMOTE_SIGNS: usize = 8;

struct ReleaseSlotOnDrop(Arc<std::sync::atomic::AtomicUsize>);

impl Drop for ReleaseSlotOnDrop {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

struct CancelOnDrop(Arc<std::sync::atomic::AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::Release);
    }
}

struct ValidatedRemoteP384 {
    spki: [u8; message_signing::P384_SPKI_LEN],
    verifying_key: p384::ecdsa::VerifyingKey,
    timeout: std::time::Duration,
    signer: Arc<dyn RemoteP384Signer>,
    handle: tokio::runtime::Handle,
    in_flight: Arc<std::sync::atomic::AtomicUsize>,
    _shutdown_tx: std::sync::mpsc::SyncSender<()>,
}

impl ValidatedRemoteP384 {
    fn new(signer: Arc<dyn RemoteP384Signer>) -> Result<Self> {
        use p384::pkcs8::DecodePublicKey as _;

        let raw_spki = signer.spki_der();
        let parsed = PartyPublicKey::from_bytes(&raw_spki)
            .map_err(|e| anyhow!("invalid remote P-384 SPKI public key: {e}"))?;
        let PartyPublicKey::EcP384(spki) = parsed else {
            bail!("remote P-384 signer returned a non-P-384 key");
        };
        let pub_key = p384::PublicKey::from_public_key_der(&spki)
            .map_err(|e| anyhow!("invalid remote P-384 SPKI DER: {e}"))?;
        let timeout = remote::clamp_remote_sign_timeout(signer.sign_timeout());
        let (startup_tx, startup_rx) =
            std::sync::mpsc::sync_channel::<std::result::Result<tokio::runtime::Handle, String>>(1);
        let (shutdown_tx, shutdown_rx) = std::sync::mpsc::sync_channel::<()>(1);
        std::thread::Builder::new()
            .name("remote-p384-signer".to_string())
            .spawn(move || {
                match tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .max_blocking_threads(8)
                    .enable_all()
                    .build()
                {
                    Ok(rt) => {
                        let _ = startup_tx.send(Ok(rt.handle().clone()));
                        let _ = shutdown_rx.recv();
                        drop(rt);
                    }
                    Err(e) => {
                        let _ = startup_tx.send(Err(e.to_string()));
                    }
                }
            })
            .map_err(|e| anyhow!("failed to spawn remote signer thread: {e}"))?;
        let handle = startup_rx
            .recv()
            .map_err(|_| anyhow!("remote signer thread exited before runtime startup"))?
            .map_err(|e| anyhow!("failed to build remote signer runtime: {e}"))?;
        Ok(Self {
            spki,
            verifying_key: p384::ecdsa::VerifyingKey::from(pub_key),
            timeout,
            signer,
            handle,
            in_flight: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            _shutdown_tx: shutdown_tx,
        })
    }

    fn sign_der_bounded(&self, message: &[u8]) -> Result<Vec<u8>> {
        let mut cur = self.in_flight.load(std::sync::atomic::Ordering::Acquire);
        loop {
            if cur >= MAX_CONCURRENT_REMOTE_SIGNS {
                return Err(anyhow!("remote P-384 signer queue is full"));
            }
            match self.in_flight.compare_exchange_weak(
                cur,
                cur.saturating_add(1),
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(next) => cur = next,
            }
        }
        let slot_guard = ReleaseSlotOnDrop(Arc::clone(&self.in_flight));
        let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let _cancel_guard = CancelOnDrop(Arc::clone(&cancelled));
        let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel(1);
        let signer = Arc::clone(&self.signer);
        let msg = message.to_vec();
        let timeout = self.timeout;
        let std_deadline = std::time::Instant::now()
            .checked_add(timeout)
            .ok_or_else(|| anyhow!("remote P-384 signing timeout overflow"))?;
        self.handle.spawn(async move {
            let _slot = slot_guard;
            if cancelled.load(std::sync::atomic::Ordering::Acquire) {
                return;
            }
            if std::time::Instant::now() >= std_deadline {
                let _ = reply_tx.send(Err(anyhow!(
                    "remote P-384 signing timed out after {:?}",
                    timeout
                )));
                return;
            }
            let deadline = tokio::time::Instant::from_std(std_deadline);
            let res = match tokio::time::timeout_at(deadline, signer.sign_der(&msg)).await {
                Ok(inner) => inner,
                Err(_) => Err(anyhow!(
                    "remote P-384 signing timed out after {:?}",
                    timeout
                )),
            };
            let _ = reply_tx.send(res);
        });
        let wait_bound = self
            .timeout
            .saturating_add(std::time::Duration::from_millis(50));
        match reply_rx.recv_timeout(wait_bound) {
            Ok(res) => res,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Err(anyhow!(
                "remote P-384 signer became unresponsive after {:?}",
                self.timeout
            )),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                Err(anyhow!("remote P-384 signer task failed"))
            }
        }
    }
}

/// Signing backend behind an [`AgentSigner`].
#[derive(Clone)]
enum SignerBackend {
    Local(SealedPartyKey),
    RemoteP384(Arc<ValidatedRemoteP384>),
    /// No key: [`AgentSigner::anonymous`].
    Anonymous,
}

impl SignerBackend {
    fn key_spec(&self) -> PartyKeySpec {
        match self {
            Self::Local(key) => key.key_spec(),
            Self::RemoteP384(_) => PartyKeySpec::EcP384,
            Self::Anonymous => PartyKeySpec::Ed25519,
        }
    }
}

/// Runs `sign`'s guard rules (when present) and signs through `backend`.
fn use_backend(
    backend: &SignerBackend,
    sign: Option<(Rules<'_>, &SigningIntent<'_>)>,
) -> Result<Opened> {
    match backend {
        SignerBackend::Local(key) => use_key(key, sign),
        SignerBackend::Anonymous => Err(anyhow!("signing refused: this signer holds no key")),
        SignerBackend::RemoteP384(remote) => {
            use p384::ecdsa::signature::Verifier as _;

            if let Some((rules, intent)) = sign {
                rules.check(intent)?;
            }
            let signature = match sign {
                None => None,
                Some((_, intent)) => {
                    let msg = intent.message();
                    let der = remote.sign_der_bounded(&msg)?;
                    let parsed = p384::ecdsa::Signature::from_der(&der)
                        .map_err(|e| anyhow!("invalid ASN.1 DER P-384 signature: {e}"))?;
                    remote.verifying_key.verify(&msg, &parsed).map_err(|e| {
                        anyhow!("remote P-384 signature failed verification against SPKI: {e}")
                    })?;
                    let encoded = match intent {
                        SigningIntent::Jwt(_) => remote::der_p384_to_p1363(&der)?.to_vec(),
                        _ => der,
                    };
                    Some(encoded)
                }
            };
            Ok(Opened {
                public_key: AgentKey::EcP384(remote.spki),
                signature,
                fee_signature: None,
            })
        }
    }
}

/// Signs for one agent key under its control guard.
#[derive(Clone)]
pub struct AgentSigner {
    backend: SignerBackend,
    public_key: AgentKey,
    guard: Arc<ControlGuard>,
}

impl fmt::Debug for AgentSigner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AgentSigner")
            .field("public_key", &self.public_key.to_hex())
            .finish_non_exhaustive()
    }
}

impl AgentSigner {
    /// The signer for an encoded party private key: Base64/PEM PKCS#8 P-384 or Base58 Ed25519.
    pub fn from_private_key(private_key: &str) -> Result<Self> {
        let key = crate::config::decode_party_private_key(private_key)?;
        resolve(&key)
    }

    /// Same as [`Self::from_private_key`], which also takes P-384 keys.
    #[deprecated(note = "use AgentSigner::from_private_key")]
    pub fn from_base58(private_key: &str) -> Result<Self> {
        Self::from_private_key(private_key)
    }

    /// Build a signer backed by a remote P-384 KMS/HSM implementation, under the
    /// guard installed or discovered for its public key.
    pub fn from_remote_p384(remote: Arc<dyn RemoteP384Signer>) -> Result<Self> {
        resolve_remote_p384_with(remote, &ControlEnv::from_process())
    }

    /// A signer with no key, for clients that send no authorization: every signature is refused.
    /// Its public key is the identity point, which no seed gives.
    pub fn anonymous() -> Result<Self> {
        let public_key = AgentKey::Ed25519(ed25519_dalek::VerifyingKey::default().to_bytes());
        Ok(Self {
            backend: SignerBackend::Anonymous,
            public_key: public_key.clone(),
            guard: Arc::new(ControlGuard::unlinked(public_key)),
        })
    }

    /// A signer whose key never opens, for tests of the failure paths.
    #[doc(hidden)]
    pub fn corrupt_for_tests() -> Self {
        let public_key = AgentKey::Ed25519(ed25519_dalek::VerifyingKey::default().to_bytes());
        Self {
            backend: SignerBackend::Local(SealedPartyKey::corrupt_for_tests()),
            public_key: public_key.clone(),
            guard: Arc::new(ControlGuard::unlinked(public_key)),
        }
    }

    pub fn public_key(&self) -> AgentKey {
        self.public_key.clone()
    }

    pub fn is_composite(&self) -> bool {
        self.public_key.is_composite()
    }

    /// True when the operational signer holds this party's keys.
    pub fn is_remote(&self) -> bool {
        self.remote().is_some()
    }

    /// The operational signer holding this party's keys, if any.
    pub fn remote(&self) -> Option<&Arc<RemoteComposite>> {
        match &self.backend {
            SignerBackend::Local(SealedPartyKey::RemoteCompositeP384MlDsa65(remote)) => Some(remote),
            _ => None,
        }
    }

    /// Strict hashing and content checks: when linked, and always with remote keys.
    pub fn strict(&self) -> bool {
        self.guard.strict() || self.is_remote()
    }

    pub fn has_root_private_keys(&self) -> bool {
        matches!(
            &self.backend,
            SignerBackend::Local(SealedPartyKey::CompositeP384MlDsa65(comp))
                if comp.root_p384.is_some() && comp.root_mldsa65.is_some()
        )
    }

    /// Operational `(P-384, ML-DSA-65)` public keys when this signer is composite.
    pub fn operational_public_keys(&self) -> Option<(PartyPublicKey, PartyPublicKey)> {
        let (_, _, op_p384, op_mldsa) = self.public_key.composite_parts()?;
        let p384 = PartyPublicKey::from_bytes(op_p384).ok()?;
        let mldsa = PartyPublicKey::from_bytes(op_mldsa).ok()?;
        Some((p384, mldsa))
    }

    /// Root `(P-384, ML-DSA-65)` public keys when this signer is composite.
    pub fn root_public_keys(&self) -> Option<(PartyPublicKey, PartyPublicKey)> {
        let (root_p384, root_mldsa, _, _) = self.public_key.composite_parts()?;
        let p384 = PartyPublicKey::from_bytes(root_p384).ok()?;
        let mldsa = PartyPublicKey::from_bytes(root_mldsa).ok()?;
        Some((p384, mldsa))
    }

    pub fn party_public_key(&self) -> PartyPublicKey {
        match &self.public_key {
            AgentKey::Ed25519(raw) => PartyPublicKey::Ed25519(*raw),
            AgentKey::EcP384(spki) => PartyPublicKey::EcP384(*spki),
            AgentKey::MlDsa65(spki) => PartyPublicKey::MlDsa65(*spki),
            AgentKey::CompositeP384MlDsa65(_) => self
                .operational_public_keys()
                .map(|(_, mldsa)| mldsa)
                .unwrap_or(PartyPublicKey::Ed25519([0u8; 32])),
        }
    }

    pub fn key_spec(&self) -> PartyKeySpec {
        self.backend.key_spec()
    }

    pub fn key_mode(&self) -> message_signing::AgentKeyMode {
        match self.public_key {
            AgentKey::Ed25519(_) => message_signing::AgentKeyMode::Single(PartyKeySpec::Ed25519),
            AgentKey::EcP384(_) => message_signing::AgentKeyMode::Single(PartyKeySpec::EcP384),
            AgentKey::MlDsa65(_) => message_signing::AgentKeyMode::Single(PartyKeySpec::MlDsa65),
            AgentKey::CompositeP384MlDsa65(_) => message_signing::AgentKeyMode::CompositeP384MlDsa65,
        }
    }

    pub fn signing_scheme(&self) -> &'static str {
        match self.public_key {
            AgentKey::Ed25519(_) => message_signing::SIGNING_SCHEME,
            AgentKey::EcP384(_) => message_signing::SIGNING_SCHEME_ECDSA_P384,
            AgentKey::MlDsa65(_) => message_signing::SIGNING_SCHEME_ML_DSA_65,
            AgentKey::CompositeP384MlDsa65(_) => {
                message_signing::SIGNING_SCHEME_COMPOSITE_P384_MLDSA65
            }
        }
    }

    pub fn guard(&self) -> &Arc<ControlGuard> {
        &self.guard
    }

    pub async fn authorize(&self, spends: &[Spend<'_>]) -> Result<Authorization, Refusal> {
        self.guard.authorize(spends).await
    }

    pub async fn release(&self, authorization: Authorization) {
        self.guard.release(authorization).await
    }

    /// A JWT for `req`, issued now; a linked agent's carries its control head.
    pub fn sign_jwt(&self, req: &JwtRequest<'_>) -> Result<String> {
        self.sign_jwt_at(req, jwt::now_secs()?)
    }

    /// [`Self::sign_jwt`] with the control head it carries.
    pub fn sign_jwt_with_head(&self, req: &JwtRequest<'_>) -> Result<(String, Option<HeadRef>)> {
        self.sign_jwt_with_head_at(req, jwt::now_secs()?, None)
    }

    /// A token for the control services of `network` (`aud` names them), valid at most
    /// [`CONTROL_TOKEN_MAX_TTL_SECS`].
    pub fn sign_control_jwt(
        &self,
        req: &JwtRequest<'_>,
        network: agent_control::Network,
    ) -> Result<(String, Option<HeadRef>)> {
        let req = JwtRequest {
            ttl_secs: control_ttl_secs(req.ttl_secs),
            ..*req
        };
        let audience = control_audience(network);
        self.sign_jwt_with_head_at(&req, jwt::now_secs()?, Some(&audience))
    }

    /// A control token for the store's network claiming `head`, the head after an append
    /// (at most [`CONTROL_TOKEN_MAX_TTL_SECS`]); `store` must hold it, pending or in its log.
    pub fn sign_control_jwt_for_head(
        &self,
        req: &JwtRequest<'_>,
        store: &ControlStore,
        lock: &ControlLock,
        head: &HeadRef,
    ) -> Result<String> {
        let held = self.held_head(store, lock, head)?;
        let req = JwtRequest {
            ttl_secs: control_ttl_secs(req.ttl_secs),
            ..*req
        };
        let audience = control_audience(held.network);
        let now = jwt::now_secs()?;

        // When a 1-hour ML-DSA-65 session is active, sign the control token with the
        // session key (`sid` header, 0 party-key signatures) while enforcing the same
        // held-head subject & audience invariants.
        if let Some(active) = session::active_session_for(&self.public_key) {
            ensure!(
                active.verified_cert().scopes().has_jwt(),
                "signing refused: active session certificate lacks 'jwt' scope"
            );
            ensure!(
                req.sub == held.party.as_str(),
                "signing refused: a control head token signs only for its own party"
            );
            let effective_ttl = req
                .ttl_secs
                .min(message_signing::agent_session::MAX_SESSION_JWT_TTL_SECS);
            let expires_at = now
                .saturating_add(effective_ttl)
                .min(active.expires_at());
            ensure!(
                expires_at > now,
                "signing refused: active session certificate has expired"
            );
            let input = jwt::session_signing_input_for(
                active.session_id(),
                &req,
                now,
                expires_at,
                Some(head),
                Some(&audience),
            )?;
            let signature = active.sign_jwt_input(input.as_bytes())?;
            telemetry::record_signing(KeyTier::Session, SigningIntentKind::Jwt);
            return Ok(format!(
                "{input}.{}",
                URL_SAFE_NO_PAD.encode(&signature)
            ));
        }

        if session::must_refuse_legacy_fallback(&self.public_key) {
            bail!(
                "signing refused: active 1-hour ML-DSA-65 session required for control JWT \
                 (legacy fallback disabled)"
            );
        }

        let input = jwt::signing_input_for(
            &self.public_key(),
            &req,
            now,
            Some(head),
            Some(&audience),
        )?;
        let signature = self.sign_under(
            Rules::HeldHeadToken(&self.guard, &held),
            &SigningIntent::Jwt(input.as_bytes()),
        )?;
        Ok(format!(
            "{input}.{}",
            URL_SAFE_NO_PAD.encode(&signature)
        ))
    }

    /// `head` as this key's store holds it: the pending entry or an entry of the log.
    fn held_head(
        &self,
        store: &ControlStore,
        lock: &ControlLock,
        head: &HeadRef,
    ) -> Result<HeldHead> {
        let stored = store.load(lock)?;
        let party_bound = verify_party_key(store.party(), self.public_key.as_bytes())
            || stored
                .as_ref()
                .is_some_and(|s| *s.log.agent_key() == self.public_key)
            || (self.public_key.is_composite()
                && session::SessionManager::composite_op_cert(&self.public_key)
                    .and_then(|b| b.to_parsed().ok())
                    .is_some_and(|(op_cert, _, _, _)| op_cert.party_id == store.party().as_str()));
        ensure!(
            party_bound,
            "signing refused: the control store is for another key"
        );
        if let Some(view) = self.guard.view() {
            ensure!(
                view.store() == store,
                "signing refused: the control store is not the one in force"
            );
        }
        let pending = match &stored {
            Some(stored) => stored.pending.clone(),
            None => store.pending(lock)?,
        };
        let in_log = stored
            .as_ref()
            .and_then(|s| s.log.entry(head.seq))
            .is_some_and(|entry| *entry.hash() == head.hash);
        let is_pending = pending
            .as_ref()
            .is_some_and(|p| p.entry.seq() == head.seq && *p.entry.hash() == head.hash);
        ensure!(
            in_log || is_pending,
            "signing refused: the local control store does not hold head seq {}",
            head.seq
        );
        Ok(HeldHead {
            head: *head,
            party: store.party().clone(),
            network: store.network(),
        })
    }

    /// A JWT for `req`, issued at `now` (seconds since the epoch).
    pub(crate) fn sign_jwt_at(&self, req: &JwtRequest<'_>, now: u64) -> Result<String> {
        self.sign_jwt_with_head_at(req, now, None).map(|(token, _)| token)
    }

    fn sign_jwt_with_head_at(
        &self,
        req: &JwtRequest<'_>,
        now: u64,
        audience: Option<&str>,
    ) -> Result<(String, Option<HeadRef>)> {
        // When a 1-hour ML-DSA-65 session is active, mint (or reuse from TokenCache)
        // a session-signed `sid` JWT locally with zero party-key calls.
        if let Some(active) = session::active_session_for(&self.public_key) {
            ensure!(
                active.verified_cert().scopes().has_jwt(),
                "signing refused: active session certificate lacks 'jwt' scope"
            );
            let head = self.guard.head();
            if let Some(view) = self.guard.view() {
                ensure!(
                    req.sub == view.state().agent_party().as_str(),
                    "signing refused: a linked agent signs tokens only for its own party"
                );
            }
            let effective_ttl = req
                .ttl_secs
                .min(message_signing::agent_session::MAX_SESSION_JWT_TTL_SECS);
            let expires_at = now
                .saturating_add(effective_ttl)
                .min(active.expires_at());
            ensure!(
                expires_at > now,
                "signing refused: active session certificate has expired"
            );
            let cache_key = token_cache::TokenCacheKey::new(
                req.sub,
                req.role,
                audience,
                req.node_name,
                req.venue_branch,
                head.as_ref(),
                Some(active.session_id()),
                effective_ttl,
            );
            if let Some(cached) =
                token_cache::get_fresh(&self.public_key, &cache_key, now)
            {
                return Ok((cached, head));
            }
            let input = jwt::session_signing_input_for(
                active.session_id(),
                req,
                now,
                expires_at,
                head.as_ref(),
                audience,
            )?;
            let signature = active.sign_jwt_input(input.as_bytes())?;
            telemetry::record_signing(KeyTier::Session, SigningIntentKind::Jwt);
            let token = format!("{input}.{}", URL_SAFE_NO_PAD.encode(&signature));
            token_cache::put(&self.public_key, cache_key, token.clone(), now, expires_at);
            return Ok((token, head));
        }

        if session::must_refuse_legacy_fallback(&self.public_key) {
            bail!("signing refused: active 1-hour ML-DSA-65 session required (legacy fallback disabled)");
        }

        // Legacy JWK path (pre-activation or explicit `SILVANA_AGENT_AUTH_MODE=legacy`),
        // still deduplicated through the process-wide TokenCache.
        let mut last = None;
        for _ in 0..2 {
            let head = self.guard.head();
            let cache_key = token_cache::TokenCacheKey::new(
                req.sub,
                req.role,
                audience,
                req.node_name,
                req.venue_branch,
                head.as_ref(),
                None,
                req.ttl_secs,
            );
            if let Some(cached) =
                token_cache::get_fresh(&self.public_key, &cache_key, now)
            {
                return Ok((cached, head));
            }
            let input =
                jwt::signing_input_for(&self.public_key(), req, now, head.as_ref(), audience)?;
            match self.sign(&SigningIntent::Jwt(input.as_bytes())) {
                Ok(signature) => {
                    let token = format!(
                        "{input}.{}",
                        URL_SAFE_NO_PAD.encode(&signature)
                    );
                    let expires_at = now.saturating_add(req.ttl_secs);
                    token_cache::put(&self.public_key, cache_key, token.clone(), now, expires_at);
                    return Ok((token, head));
                }
                Err(e) if self.guard.head() != head => last = Some(e),
                Err(e) => return Err(e),
            }
        }
        Err(last.unwrap_or_else(|| anyhow!("signing refused: the control head kept changing")))
    }

    /// Signs a built control log entry for this key; it must follow the guard's head.
    pub fn sign_control_entry(&self, pending: &PendingEntry) -> Result<SignedEntry> {
        let entry = pending.entry();
        ensure!(
            *entry.agent_key() == self.public_key(),
            "signing refused: the control entry is for another key"
        );
        match self.guard.view() {
            None => ensure!(
                entry.seq() == 1 && entry.prev().as_bytes().iter().all(|b| *b == 0),
                "signing refused: an unlinked agent signs only the first control entry"
            ),
            Some(view) => {
                let head = view.head();
                ensure!(
                    entry.agent_party() == view.state().agent_party()
                        && entry.network() == view.state().network(),
                    "signing refused: the control entry is for another party or network"
                );
                ensure!(
                    Some(entry.seq()) == head.seq.checked_add(1) && *entry.prev() == head.hash,
                    "signing refused: the control entry (seq {}) does not follow the head (seq {})",
                    entry.seq(),
                    head.seq
                );
            }
        }
        let signature = self.sign(&SigningIntent::ControlEntry(pending.signable()))?;
        pending
            .finish(signature)
            .map_err(|e| anyhow!("signing failed: {}", e.code_name()))
    }

    /// Signs a receipt over its canonical bytes; only a linked agent signs receipts.
    pub fn sign_receipt(&self, receipt: &Receipt) -> Result<Vec<u8>> {
        let signable = receipt
            .signable()
            .map_err(|e| anyhow!("signing refused: the receipt does not encode ({})", e.code_name()))?;
        self.sign(&SigningIntent::Receipt(&signable))
    }

    /// [`Self::sign_receipt`] for either version; v2 encodes only for an executed command.
    pub fn sign_any_receipt(&self, receipt: &AnyReceipt) -> Result<Vec<u8>> {
        let signable = receipt
            .signable()
            .map_err(|e| anyhow!("signing refused: the receipt does not encode ({})", e.code_name()))?;
        self.sign(&SigningIntent::Receipt(&signable))
    }

    /// Signs a claim of the accepted head over its canonical bytes.
    pub fn sign_head_claim(&self, claim: &HeadClaim) -> Result<Vec<u8>> {
        let signable = claim
            .signable()
            .map_err(|e| anyhow!("signing refused: the head claim does not encode ({})", e.code_name()))?;
        self.sign(&SigningIntent::HeadClaim(&signable))
    }

    /// Sign a canonical 1-hour `ML-DSA-65` session certificate with the root party key.
    pub fn sign_session_cert(&self, canonical: &[u8]) -> Result<MessageSignatureData> {
        let signature = self.sign(&SigningIntent::SessionCert(canonical))?;
        Ok(self.message_signature(&signature))
    }

    /// [`Self::sign_session_cert`] for async callers.
    pub async fn sign_session_cert_async(&self, canonical: &[u8]) -> Result<MessageSignatureData> {
        let (signature, _) = self.sign_full_async(&SigningIntent::SessionCert(canonical)).await?;
        Ok(self.message_signature(&signature))
    }

    /// The `ed25519-sha256-v1`, `ecdsa-p384-sha256-v1`, or `ml-dsa-65-sha256-v1` signature of a
    /// request canonical. Uses the active 1-hour `ML-DSA-65` session key for operational RPCs
    /// (`Prepare*`, `Execute*`, `PayFee`) and always uses the root party key for onboarding RPCs.
    pub fn sign_request(&self, canonical: &[u8]) -> Result<MessageSignatureData> {
        let Some(kind) = RequestKind::of(canonical) else {
            bail!("signing refused: not a request the agent sends");
        };
        if !kind.is_onboarding() {
            if let Some(active) = session::active_session_for(&self.public_key) {
                ensure!(
                    active.verified_cert().scopes().has_request(),
                    "signing refused: active session certificate lacks 'request' scope"
                );
                let sig = active.sign_request_canonical(canonical)?;
                telemetry::record_signing(KeyTier::Session, SigningIntentKind::Request);
                return Ok(sig);
            }
            if session::must_refuse_legacy_fallback(&self.public_key) {
                bail!("signing refused: active 1-hour ML-DSA-65 session required for request signing");
            }
        }
        let signature = self.sign(&SigningIntent::Request(canonical))?;
        Ok(self.message_signature(&signature))
    }

    /// The `ed25519-sha256-v1`, `ecdsa-p384-sha256-v1`, or `ml-dsa-65-sha256-v1` signature of a
    /// fee authorization — ALWAYS signed directly by the root party key (Q1).
    pub fn sign_fee_consent(
        &self,
        authorization: &Authorization,
        consent: &FeeConsent<'_>,
    ) -> Result<MessageSignatureData> {
        let signature = self.fee_consent_signature(authorization, consent, None)?;
        Ok(self.message_signature(&signature))
    }

    fn fee_consent_signature(
        &self,
        authorization: &Authorization,
        consent: &FeeConsent<'_>,
        server_signature: Option<&[u8]>,
    ) -> Result<Vec<u8>> {
        let canonical = consent.canonical();
        self.sign(&SigningIntent::FeeConsent {
            canonical: &canonical,
            authorization,
            consent,
            server_signature,
        })
    }

    /// The base64 signature of a prepared-transaction hash — ALWAYS signed by the party key.
    pub fn sign_transaction(&self, authorization: &Authorization, hash: &TxHash) -> Result<String> {
        let signature = self.sign(&SigningIntent::Transaction {
            hash,
            authorization,
            context: None,
            fee: None,
        })?;
        Ok(STANDARD.encode(&signature))
    }

    /// Multi-signature interactive transaction authorization:
    /// - Single-key agents return 1 `CantonSignature`.
    /// - Composite 2-of-2 agents return 2 `CantonSignature`s (`op_p384` DER + `op_mldsa65` raw),
    ///   each carrying its own `signed_by` Canton fingerprint and `key_spec`.
    pub fn sign_transaction_multi(
        &self,
        authorization: &Authorization,
        hash: &TxHash,
    ) -> Result<Vec<orderbook_proto::ledger::CantonSignature>> {
        let signature = self.sign(&SigningIntent::Transaction {
            hash,
            authorization,
            context: None,
            fee: None,
        })?;
        self.canton_signatures(&signature)
    }

    /// A transaction's signatures and, with `fee`, its fee consent's. A remote signer signs both
    /// in one call from the transaction; local keys make the two calls above.
    pub fn sign_transaction_with_fees(
        &self,
        authorization: &Authorization,
        hash: &TxHash,
        context: &TxContext<'_>,
        fee: Option<&FeeConsent<'_>>,
    ) -> Result<SignedTransaction> {
        if let Some(consent) = fee {
            ensure!(
                matches!(consent, FeeConsent::Transaction { transaction_id, .. } if *transaction_id == context.transaction_id),
                "signing refused: the fee consent is for another transaction"
            );
        }
        if self.is_remote() {
            let signed = self.sign_full(&SigningIntent::Transaction {
                hash,
                authorization,
                context: Some(context),
                fee,
            })?;
            return self.remotely_signed(fee, signed);
        }
        let (signature, party_signatures) = if self.is_composite() {
            (String::new(), self.sign_transaction_multi(authorization, hash)?)
        } else {
            (self.sign_transaction(authorization, hash)?, Vec::new())
        };
        let fee_signatures = match fee {
            None => None,
            Some(consent) => Some(self.sign_fee_consent_multi(authorization, consent)?),
        };
        Ok(SignedTransaction {
            signature,
            party_signatures,
            fee_signatures,
        })
    }

    /// [`Self::sign_transaction_with_fees`] for async callers: a remote signer's answer is
    /// awaited, so their worker is free meanwhile.
    pub async fn sign_transaction_with_fees_async(
        &self,
        authorization: &Authorization,
        hash: &TxHash,
        context: &TxContext<'_>,
        fee: Option<&FeeConsent<'_>>,
    ) -> Result<SignedTransaction> {
        if !self.is_remote() {
            return self.sign_transaction_with_fees(authorization, hash, context, fee);
        }
        if let Some(consent) = fee {
            ensure!(
                matches!(consent, FeeConsent::Transaction { transaction_id, .. } if *transaction_id == context.transaction_id),
                "signing refused: the fee consent is for another transaction"
            );
        }
        let signed = self
            .sign_full_async(&SigningIntent::Transaction {
                hash,
                authorization,
                context: Some(context),
                fee,
            })
            .await?;
        self.remotely_signed(fee, signed)
    }

    /// A remote signer's transaction signature and, when `fee` asked for one, its fee consent's.
    fn remotely_signed(
        &self,
        fee: Option<&FeeConsent<'_>>,
        (signature, fee_signature): (Vec<u8>, Option<Vec<u8>>),
    ) -> Result<SignedTransaction> {
        let fee_signatures = match (fee, fee_signature) {
            (None, None) => None,
            (Some(_), Some(signature)) => Some(self.message_signatures(&signature)?),
            _ => bail!("signing failed: the fee consent was not signed with the transaction"),
        };
        Ok(SignedTransaction {
            signature: String::new(),
            party_signatures: self.canton_signatures(&signature)?,
            fee_signatures,
        })
    }

    fn canton_signatures(&self, signature: &[u8]) -> Result<Vec<orderbook_proto::ledger::CantonSignature>> {
        if self.is_composite() {
            let (op_p384_pk, op_mldsa_pk) = self
                .operational_public_keys()
                .ok_or_else(|| anyhow!("missing composite operational public keys"))?;
            let (p384_der, mldsa_sig) =
                message_signing::decode_composite_p384_mldsa65_signature(signature)?;
            Ok(vec![
                orderbook_proto::ledger::CantonSignature {
                    signature: STANDARD.encode(p384_der),
                    signed_by: op_p384_pk.canton_fingerprint(),
                    key_spec: orderbook_proto::ledger::PartyKeySpec::EcP384 as i32,
                },
                orderbook_proto::ledger::CantonSignature {
                    signature: STANDARD.encode(mldsa_sig),
                    signed_by: op_mldsa_pk.canton_fingerprint(),
                    key_spec: orderbook_proto::ledger::PartyKeySpec::MlDsa65 as i32,
                },
            ])
        } else {
            let pk = self.party_public_key();
            let proto_spec = match pk.key_spec() {
                PartyKeySpec::Ed25519 => orderbook_proto::ledger::PartyKeySpec::Ed25519 as i32,
                PartyKeySpec::EcP384 => orderbook_proto::ledger::PartyKeySpec::EcP384 as i32,
                PartyKeySpec::MlDsa65 => orderbook_proto::ledger::PartyKeySpec::MlDsa65 as i32,
            };
            Ok(vec![orderbook_proto::ledger::CantonSignature {
                signature: STANDARD.encode(signature),
                signed_by: pk.canton_fingerprint(),
                key_spec: proto_spec,
            }])
        }
    }

    /// Multi-signature fee authorization (`TxFeesAuthorization` / `PayFeeAuthorization`):
    /// - Single-key agents return 1 `MessageSignatureData`.
    /// - Composite 2-of-2 agents return 2 `MessageSignatureData`s (`ecdsa-p384-sha256-v1` +
    ///   `ml-dsa-65-sha256-v1`) over the same canonical bytes.
    pub fn sign_fee_consent_multi(
        &self,
        authorization: &Authorization,
        consent: &FeeConsent<'_>,
    ) -> Result<Vec<MessageSignatureData>> {
        let signature = self.fee_consent_signature(authorization, consent, None)?;
        self.message_signatures(&signature)
    }

    /// [`Self::sign_fee_consent_multi`] carrying the ledger service's signature of the fee
    /// schedule, which a remote signer checks.
    pub fn sign_attested_fee_consent_multi(
        &self,
        authorization: &Authorization,
        consent: &FeeConsent<'_>,
        server_signature: &[u8],
    ) -> Result<Vec<MessageSignatureData>> {
        let signature = self.fee_consent_signature(authorization, consent, Some(server_signature))?;
        self.message_signatures(&signature)
    }

    fn message_signatures(&self, signature: &[u8]) -> Result<Vec<MessageSignatureData>> {
        if self.is_composite() {
            let (op_p384_pk, op_mldsa_pk) = self
                .operational_public_keys()
                .ok_or_else(|| anyhow!("missing composite operational public keys"))?;
            let (p384_der, mldsa_sig) =
                message_signing::decode_composite_p384_mldsa65_signature(signature)?;
            Ok(vec![
                MessageSignatureData {
                    signature_b64: STANDARD.encode(p384_der),
                    public_key_b64url: URL_SAFE_NO_PAD.encode(op_p384_pk.as_bytes()),
                    signing_scheme: message_signing::SIGNING_SCHEME_ECDSA_P384.to_string(),
                },
                MessageSignatureData {
                    signature_b64: STANDARD.encode(mldsa_sig),
                    public_key_b64url: URL_SAFE_NO_PAD.encode(op_mldsa_pk.as_bytes()),
                    signing_scheme: message_signing::SIGNING_SCHEME_ML_DSA_65.to_string(),
                },
            ])
        } else {
            Ok(vec![self.message_signature(signature)])
        }
    }

    /// Sign an onboarding/topology request canonical with operational keys, returning 2 individual
    /// `MessageSignatureData` entries (`ecdsa-p384-sha256-v1` + `ml-dsa-65-sha256-v1`) for composite
    /// agents (or 1 entry for single-key agents).
    pub fn sign_operational_message_signatures(
        &self,
        canonical: &[u8],
    ) -> Result<Vec<MessageSignatureData>> {
        let signature = self.sign(&SigningIntent::Request(canonical))?;
        self.message_signatures(&signature)
    }

    /// Sign a 34-byte Canton topology transaction hash (a SHA-256 multihash, [`check_multihash`])
    /// with the composite root 2-of-2 quorum and/or operational 2-of-2 quorum.
    pub fn sign_topology_tx_hash(
        &self,
        tx_hash: &[u8],
        with_root: bool,
        with_op: bool,
    ) -> Result<Vec<orderbook_proto::ledger::CantonSignature>> {
        check_multihash(tx_hash)?;
        ensure!(!self.is_remote(), "signing refused: topology is signed in a ceremony");
        let SignerBackend::Local(SealedPartyKey::CompositeP384MlDsa65(comp)) = &self.backend else {
            bail!("sign_topology_tx_hash requires a composite P-384+ML-DSA-65 signer");
        };
        let mut out = Vec::new();
        if with_root {
            let root_p384 = comp.root_p384.as_ref().ok_or_else(|| {
                anyhow!("root P-384 private key is detached; pass --root-keys-file <PATH>")
            })?;
            let root_mldsa = comp.root_mldsa65.as_ref().ok_or_else(|| {
                anyhow!("root ML-DSA-65 private key is detached; pass --root-keys-file <PATH>")
            })?;
            let (r_p384_spki, r_p384_sig) = sign_p384_secret(root_p384, Some(Cow::Borrowed(tx_hash)))?;
            let (r_mldsa_spki, r_mldsa_sig) =
                sign_mldsa65_sealed(root_mldsa, Some(Cow::Borrowed(tx_hash)))?;
            ensure!(
                r_p384_spki == comp.root_p384_spki && r_mldsa_spki == comp.root_mldsa65_spki,
                "root private keys do not match pinned root SPKIs"
            );
            let p384_sig = r_p384_sig.ok_or_else(|| anyhow!("missing root P-384 signature"))?;
            let mldsa_sig = r_mldsa_sig.ok_or_else(|| anyhow!("missing root ML-DSA-65 signature"))?;
            out.push(orderbook_proto::ledger::CantonSignature {
                signature: STANDARD.encode(&p384_sig),
                signed_by: PartyPublicKey::EcP384(r_p384_spki).canton_fingerprint(),
                key_spec: orderbook_proto::ledger::PartyKeySpec::EcP384 as i32,
            });
            out.push(orderbook_proto::ledger::CantonSignature {
                signature: STANDARD.encode(&mldsa_sig),
                signed_by: PartyPublicKey::MlDsa65(r_mldsa_spki).canton_fingerprint(),
                key_spec: orderbook_proto::ledger::PartyKeySpec::MlDsa65 as i32,
            });
        }
        if with_op {
            let (op_p384_spki, op_p384_sig) =
                sign_p384_secret(&comp.op_p384, Some(Cow::Borrowed(tx_hash)))?;
            let (op_mldsa_spki, op_mldsa_sig) =
                sign_mldsa65_sealed(&comp.op_mldsa65, Some(Cow::Borrowed(tx_hash)))?;
            let p384_sig = op_p384_sig.ok_or_else(|| anyhow!("missing op P-384 signature"))?;
            let mldsa_sig = op_mldsa_sig.ok_or_else(|| anyhow!("missing op ML-DSA-65 signature"))?;
            out.push(orderbook_proto::ledger::CantonSignature {
                signature: STANDARD.encode(&p384_sig),
                signed_by: PartyPublicKey::EcP384(op_p384_spki).canton_fingerprint(),
                key_spec: orderbook_proto::ledger::PartyKeySpec::EcP384 as i32,
            });
            out.push(orderbook_proto::ledger::CantonSignature {
                signature: STANDARD.encode(&mldsa_sig),
                signed_by: PartyPublicKey::MlDsa65(op_mldsa_spki).canton_fingerprint(),
                key_spec: orderbook_proto::ledger::PartyKeySpec::MlDsa65 as i32,
            });
        }
        telemetry::record_signing(KeyTier::Party, SigningIntentKind::Onboarding);
        Ok(out)
    }

    /// Sign a root delegation document (`silvana.party-op-cert.v1` or `silvana.party-root-link.v1`)
    /// with the composite 2-of-2 root quorum (`SHA-256(canonical)`), returning framed composite bytes.
    pub fn sign_root_delegation_canonical(&self, canonical: &[u8]) -> Result<Vec<u8>> {
        ensure!(
            canonical.starts_with(message_signing::agent_session::PARTY_DELEGATION_SCHEME_PREFIX),
            "signing refused: not a party delegation document"
        );
        ensure!(!self.is_remote(), "signing refused: root signatures come from a ceremony");
        let SignerBackend::Local(SealedPartyKey::CompositeP384MlDsa65(comp)) = &self.backend else {
            bail!("sign_root_delegation_canonical requires a composite P-384+ML-DSA-65 signer");
        };
        let root_p384 = comp.root_p384.as_ref().ok_or_else(|| {
            anyhow!("root P-384 private key is detached; pass --root-keys-file <PATH>")
        })?;
        let root_mldsa = comp.root_mldsa65.as_ref().ok_or_else(|| {
            anyhow!("root ML-DSA-65 private key is detached; pass --root-keys-file <PATH>")
        })?;
        let digest = Sha256::digest(canonical).to_vec();
        let (r_p384_spki, r_p384_sig) =
            sign_p384_secret(root_p384, Some(Cow::Borrowed(digest.as_slice())))?;
        let (r_mldsa_spki, r_mldsa_sig) =
            sign_mldsa65_sealed(root_mldsa, Some(Cow::Borrowed(digest.as_slice())))?;
        ensure!(
            r_p384_spki == comp.root_p384_spki && r_mldsa_spki == comp.root_mldsa65_spki,
            "root private keys do not match pinned root SPKIs"
        );
        let p384_der = r_p384_sig.ok_or_else(|| anyhow!("missing root P-384 signature"))?;
        let mldsa_sig = r_mldsa_sig.ok_or_else(|| anyhow!("missing root ML-DSA-65 signature"))?;
        telemetry::record_signing(KeyTier::Party, SigningIntentKind::SessionCert);
        message_signing::encode_composite_p384_mldsa65_signature(&p384_der, &mldsa_sig)
    }

    /// Sign a `rotate_agent_key` control-log entry with:
    /// - Operational rotation (`old_root == new_root`): current root 2-of-2 + `new_signer` operational 2-of-2.
    /// - Root rotation (`old_root != new_root`): current root 2-of-2 + `new_signer` new root 2-of-2 (PoP).
    pub fn sign_control_rotation_entry(
        &self,
        pending: &PendingEntry,
        new_signer: &AgentSigner,
    ) -> Result<SignedEntry> {
        let entry = pending.entry();
        let agent_control::EntryBody::RotateAgentKey(body) = entry.body() else {
            bail!("sign_control_rotation_entry requires a rotate_agent_key entry");
        };
        ensure!(
            *entry.agent_key() == self.public_key(),
            "signing refused: rotate_agent_key entry is for another current key"
        );
        ensure!(
            body.new_agent_key == new_signer.public_key(),
            "signing refused: rotate_agent_key new_agent_key does not match new signer"
        );
        ensure!(!self.is_remote(), "signing refused: root signatures come from a ceremony");
        let SignerBackend::Local(SealedPartyKey::CompositeP384MlDsa65(comp)) = &self.backend else {
            bail!("sign_control_rotation_entry requires a composite signer");
        };
        let root_p384 = comp.root_p384.as_ref().ok_or_else(|| {
            anyhow!("root P-384 private key is detached; pass --root-keys-file <PATH>")
        })?;
        let root_mldsa = comp.root_mldsa65.as_ref().ok_or_else(|| {
            anyhow!("root ML-DSA-65 private key is detached; pass --root-keys-file <PATH>")
        })?;
        let msg = pending.signable().bytes();
        let (_, r_p384_sig) = sign_p384_secret(root_p384, Some(Cow::Borrowed(msg)))?;
        let (_, r_mldsa_sig) = sign_mldsa65_sealed(root_mldsa, Some(Cow::Borrowed(msg)))?;
        let sig1 = message_signing::encode_composite_p384_mldsa65_signature(
            &r_p384_sig.ok_or_else(|| anyhow!("missing root P-384 signature"))?,
            &r_mldsa_sig.ok_or_else(|| anyhow!("missing root ML-DSA-65 signature"))?,
        )?;
        let self_pk = self.public_key();
        let new_pk = new_signer.public_key();
        let old_root = self_pk.root_spki_bytes();
        let new_root = new_pk.root_spki_bytes();
        let sig2 = if old_root == new_root {
            new_signer.sign(&SigningIntent::ControlEntry(pending.signable()))?
        } else {
            let SignerBackend::Local(SealedPartyKey::CompositeP384MlDsa65(new_comp)) =
                &new_signer.backend
            else {
                bail!("root rotation requires a composite new signer");
            };
            let new_root_p384 = new_comp.root_p384.as_ref().ok_or_else(|| {
                anyhow!("new root P-384 private key is required to prove possession on root rotation")
            })?;
            let new_root_mldsa = new_comp.root_mldsa65.as_ref().ok_or_else(|| {
                anyhow!("new root ML-DSA-65 private key is required to prove possession on root rotation")
            })?;
            let (_, nr_p384_sig) = sign_p384_secret(new_root_p384, Some(Cow::Borrowed(msg)))?;
            let (_, nr_mldsa_sig) = sign_mldsa65_sealed(new_root_mldsa, Some(Cow::Borrowed(msg)))?;
            message_signing::encode_composite_p384_mldsa65_signature(
                &nr_p384_sig.ok_or_else(|| anyhow!("missing new root P-384 signature"))?,
                &nr_mldsa_sig.ok_or_else(|| anyhow!("missing new root ML-DSA-65 signature"))?,
            )?
        };
        let dual_sig = agent_control::encode_composite_rotation_signature(&sig1, &sig2)
            .map_err(|e| anyhow!("rotation signature encoding failed: {}", e.code_name()))?;
        pending
            .finish(dual_sig)
            .map_err(|e| anyhow!("rotation entry verification failed: {}", e.code_name()))
    }

    /// Signs a `rotate_agent_key` entry that recovers the operational pair: the roots sign it, and
    /// the new pair it rotates to proves possession; the old pair takes no part.
    pub fn sign_control_recovery_entry(&self, pending: &PendingEntry) -> Result<SignedEntry> {
        let entry = pending.entry();
        let agent_control::EntryBody::RotateAgentKey(body) = entry.body() else {
            bail!("sign_control_recovery_entry requires a rotate_agent_key entry");
        };
        ensure!(
            body.new_agent_key == self.public_key(),
            "signing refused: the recovery entry rotates to another key"
        );
        let old = entry.agent_key();
        ensure!(
            old != &self.public_key
                && old.root_spki_bytes().is_some()
                && old.root_spki_bytes() == self.public_key.root_spki_bytes(),
            "signing refused: a recovery replaces the operational pair under the same roots"
        );
        ensure!(!self.is_remote(), "signing refused: root signatures come from a ceremony");
        let SignerBackend::Local(SealedPartyKey::CompositeP384MlDsa65(comp)) = &self.backend else {
            bail!("sign_control_recovery_entry requires a composite signer");
        };
        let root_p384 = comp.root_p384.as_ref().ok_or_else(|| {
            anyhow!("root P-384 private key is detached; pass --root-keys-file <PATH>")
        })?;
        let root_mldsa = comp.root_mldsa65.as_ref().ok_or_else(|| {
            anyhow!("root ML-DSA-65 private key is detached; pass --root-keys-file <PATH>")
        })?;
        let msg = pending.signable().bytes();
        let (_, r_p384_sig) = sign_p384_secret(root_p384, Some(Cow::Borrowed(msg)))?;
        let (_, r_mldsa_sig) = sign_mldsa65_sealed(root_mldsa, Some(Cow::Borrowed(msg)))?;
        let roots = message_signing::encode_composite_p384_mldsa65_signature(
            &r_p384_sig.ok_or_else(|| anyhow!("missing root P-384 signature"))?,
            &r_mldsa_sig.ok_or_else(|| anyhow!("missing root ML-DSA-65 signature"))?,
        )?;
        let pair = self.sign(&SigningIntent::ControlEntry(pending.signable()))?;
        let dual_sig = agent_control::encode_composite_rotation_signature(&roots, &pair)
            .map_err(|e| anyhow!("rotation signature encoding failed: {}", e.code_name()))?;
        pending
            .finish(dual_sig)
            .map_err(|e| anyhow!("rotation entry verification failed: {}", e.code_name()))
    }

    /// Signs an order's canonical JSON (sorted keys, placed by the agent).
    /// When a 1-hour `ML-DSA-65` session is active, emits `canonical_order_v2` (with `"sid"`)
    /// signed locally by the session key (0 party-key calls).
    pub fn sign_order(&self, order: &OrderToSign<'_>) -> Result<SignedOrder> {
        if let Some(active) = session::active_session_for(&self.public_key) {
            ensure!(
                active.verified_cert().scopes().has_order(),
                "signing refused: active session certificate lacks 'order' scope"
            );
            let signed = active.sign_order_v2(order)?;
            telemetry::record_signing(KeyTier::Session, SigningIntentKind::Order);
            return Ok(signed);
        }
        if session::must_refuse_legacy_fallback(&self.public_key) {
            bail!("signing refused: active 1-hour ML-DSA-65 session required for order signing");
        }
        let mut fields = BTreeMap::new();
        fields.insert(
            "market_id",
            serde_json::Value::String(order.market_id.to_string()),
        );
        fields.insert("nonce", serde_json::json!(order.nonce));
        fields.insert(
            "order_type",
            serde_json::Value::String(order.order_type.to_string()),
        );
        fields.insert("placed_by", serde_json::Value::String("agent".to_string()));
        fields.insert("price", serde_json::Value::String(order.price.to_string()));
        fields.insert(
            "quantity",
            serde_json::Value::String(order.quantity.to_string()),
        );
        let signed_data =
            serde_json::to_vec(&fields).context("failed to serialize order for signing")?;
        let signature = self.sign(&SigningIntent::Order(&signed_data))?;
        Ok(SignedOrder {
            signature: STANDARD.encode(&signature),
            signed_data,
        })
    }

    /// Verify an order signature created by either an active/archived 1-hour `ML-DSA-65` session
    /// (when `signed_data` contains `"sid"`) or directly by the party key (legacy orders).
    pub fn verify_order_signature(&self, signed_data: &[u8], signature_b64: &str) -> bool {
        self.check_order_signature(signed_data, signature_b64) == OrderSignature::Valid
    }

    /// [`AgentSigner::verify_order_signature`], with `Unknown` when the record of the order's
    /// session cannot be read now.
    pub fn check_order_signature(&self, signed_data: &[u8], signature_b64: &str) -> OrderSignature {
        let valid = |ok: bool| if ok { OrderSignature::Valid } else { OrderSignature::Invalid };
        if let Some(sid) = message_signing::agent_session::extract_order_session_id(signed_data) {
            let cert = match session::find_public_cert_for(&self.public_key, &sid) {
                session::CertLookup::Found(cert) => cert,
                session::CertLookup::Absent => return OrderSignature::Invalid,
                session::CertLookup::Unavailable => return OrderSignature::Unknown,
            };
            return valid(
                cert.scopes().has_order()
                    && message_signing::verify_canton_hash_signature(
                        cert.session_public_key(),
                        signed_data,
                        signature_b64,
                    )
                    .is_ok(),
            );
        }
        valid(crate::auth::verify_order_signature_with_agent_key(
            &self.public_key,
            signed_data,
            signature_b64,
        ))
    }

    /// The base64 signature of the onboarding multihash.
    pub fn sign_onboarding_multihash(&self, multihash: &[u8]) -> Result<String> {
        let signature = self.sign(&SigningIntent::OnboardingMultihash(multihash))?;
        Ok(STANDARD.encode(&signature))
    }

    /// The base64 signature of bytes given to the `sign` command; refused for a key with a
    /// control store under the default control directory.
    pub fn sign_raw_cli(&self, bytes: &[u8]) -> Result<String> {
        self.sign_raw_cli_with(bytes, &ControlEnv::from_process())
    }

    /// [`Self::sign_raw_cli`] with the control directory of `env`.
    pub fn sign_raw_cli_with(&self, bytes: &[u8], env: &ControlEnv) -> Result<String> {
        refuse_with_control_store(self.public_key.as_bytes(), env)?;
        let signature = self.sign(&SigningIntent::RawCli(bytes))?;
        Ok(STANDARD.encode(&signature))
    }

    fn sign(&self, intent: &SigningIntent<'_>) -> Result<Vec<u8>> {
        self.sign_under(Rules::Guard(&self.guard), intent)
    }

    fn sign_under(&self, rules: Rules<'_>, intent: &SigningIntent<'_>) -> Result<Vec<u8>> {
        self.sign_under_full(rules, intent).map(|(signature, _)| signature)
    }

    /// The signature, and the fee consent's when a remote signer signed it with a transaction.
    fn sign_full(&self, intent: &SigningIntent<'_>) -> Result<(Vec<u8>, Option<Vec<u8>>)> {
        self.sign_under_full(Rules::Guard(&self.guard), intent)
    }

    fn sign_under_full(
        &self,
        rules: Rules<'_>,
        intent: &SigningIntent<'_>,
    ) -> Result<(Vec<u8>, Option<Vec<u8>>)> {
        ensure!(
            self.guard.public_key() == self.public_key,
            "signing refused: the guard is for another key"
        );
        let opened = use_backend(&self.backend, Some((rules, intent)))?;
        self.signed(intent, opened)
    }

    /// [`Self::sign_full`] for async callers: a remote signer's answer is awaited, so their
    /// worker is free meanwhile; local keys sign as `sign_full` does.
    async fn sign_full_async(&self, intent: &SigningIntent<'_>) -> Result<(Vec<u8>, Option<Vec<u8>>)> {
        let Some(remote) = self.remote() else {
            return self.sign_full(intent);
        };
        ensure!(
            self.guard.public_key() == self.public_key,
            "signing refused: the guard is for another key"
        );
        Rules::Guard(&self.guard).check(intent)?;
        let (public_key, signature, fee_signature) = remote.sign_intent_async(intent).await?;
        self.signed(
            intent,
            Opened {
                public_key,
                signature: Some(signature),
                fee_signature,
            },
        )
    }

    /// The signature `opened` holds for `intent`, made by this signer's key.
    fn signed(&self, intent: &SigningIntent<'_>, opened: Opened) -> Result<(Vec<u8>, Option<Vec<u8>>)> {
        ensure!(
            opened.public_key == self.public_key,
            "signing refused: the key changed"
        );
        let sig = opened.signature.ok_or_else(|| anyhow!("signing failed"))?;
        let kind = match intent {
            SigningIntent::Transaction { .. } => SigningIntentKind::Transaction,
            SigningIntent::FeeConsent { .. } => SigningIntentKind::FeeConsent,
            SigningIntent::SessionCert(_) => SigningIntentKind::SessionCert,
            SigningIntent::Jwt(_) => SigningIntentKind::Jwt,
            SigningIntent::Request(canonical) => {
                if RequestKind::of(canonical).is_some_and(RequestKind::is_onboarding) {
                    SigningIntentKind::Onboarding
                } else {
                    SigningIntentKind::Request
                }
            }
            SigningIntent::Order(_) => SigningIntentKind::Order,
            SigningIntent::OnboardingMultihash(_) => SigningIntentKind::Onboarding,
            SigningIntent::ControlEntry(_)
            | SigningIntent::Receipt(_)
            | SigningIntent::HeadClaim(_) => SigningIntentKind::Control,
            SigningIntent::RawCli(_) => SigningIntentKind::RawCli,
        };
        telemetry::record_signing(KeyTier::Party, kind);
        Ok((sig, opened.fee_signature))
    }

    fn message_signature(&self, signature: &[u8]) -> MessageSignatureData {
        MessageSignatureData {
            signature_b64: STANDARD.encode(signature),
            public_key_b64url: URL_SAFE_NO_PAD.encode(self.public_key.as_bytes()),
            signing_scheme: self.signing_scheme().to_string(),
        }
    }
}

/// The quote a signature commits to.
#[derive(Clone, Copy, Debug)]
pub struct QuoteIntent<'a> {
    pub quote_id: &'a str,
    pub market_id: &'a str,
    pub side: &'a str,
    pub base_amount: &'a str,
    pub quote_amount: &'a str,
    pub user_party: &'a str,
    pub lp_fee: Option<&'a str>,
}

/// Signs RFQ V2 quotes with the quote key, under the agent's guard.
#[derive(Clone)]
pub struct QuoteSigner {
    key: AtomicQuoteKey,
    guard: Arc<ControlGuard>,
}

impl fmt::Debug for QuoteSigner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QuoteSigner")
            .field("pub_spki_hex", &self.key.pub_spki_hex)
            .finish_non_exhaustive()
    }
}

impl QuoteSigner {
    pub fn new(key: AtomicQuoteKey, guard: Arc<ControlGuard>) -> Self {
        Self { key, guard }
    }

    pub fn pub_spki_hex(&self) -> &str {
        &self.key.pub_spki_hex
    }

    pub fn guard(&self) -> &Arc<ControlGuard> {
        &self.guard
    }

    /// Authorizes the quote, then signs the canonical built from `fields` (DER hex); a failed
    /// signature releases it.
    pub async fn authorize_and_sign(
        &self,
        intent: &QuoteIntent<'_>,
        fields: &atomic_quote::CanonicalQuoteFields<'_>,
    ) -> Result<String> {
        let authorization = self
            .guard
            .authorize(&[Spend::Quote {
                quote_id: intent.quote_id,
            }])
            .await?;
        match self.use_quote_key(&authorization, intent, fields).await {
            Ok(signature) => Ok(signature),
            Err(e) => {
                self.guard.release(authorization).await;
                Err(e)
            }
        }
    }

    /// Opens the quote key: the only place its scalar is exposed.
    async fn use_quote_key(
        &self,
        authorization: &Authorization,
        intent: &QuoteIntent<'_>,
        fields: &atomic_quote::CanonicalQuoteFields<'_>,
    ) -> Result<String> {
        ensure!(
            authorization.issued_by(self.guard.id()),
            "signing refused: the authorization is for another key"
        );
        let canonical = atomic_quote::build_canonical_message(fields)?;
        ensure!(
            fields.quote_nonce == intent.quote_id
                && canonical.starts_with("msg_type=silvana.atomic-dvp.quote.")
                && canonical.contains(&format!("\nquote_nonce={}\n", intent.quote_id)),
            "signing refused: not the canonical of this quote"
        );
        match self.key.remote_signer() {
            Some(remote) => remote.sign_quote_async(fields, &canonical).await,
            None => {
                let scalar = self.key.scalar()?;
                atomic_quote::sign_quote_scalar(&scalar, &canonical)
            }
        }
    }
}

/// Most keys one process signs for.
const MAX_GUARDS: usize = 4096;

/// One guard per public key, shared by every signer for that key.
static GUARDS: Mutex<BTreeMap<AgentKey, Arc<ControlGuard>>> = Mutex::new(BTreeMap::new());

/// Installs `guard` for its key; a different guard for the same key is refused.
pub fn install(guard: Arc<ControlGuard>) -> Result<()> {
    let mut guards = crate::sync::lock(&GUARDS);
    match guards.get(&guard.public_key()) {
        Some(existing) if Arc::ptr_eq(existing, &guard) => Ok(()),
        Some(_) => bail!("a different control guard is already installed for this key"),
        None => {
            ensure!(
                guards.len() < MAX_GUARDS,
                "too many signing keys in one process"
            );
            guards.insert(guard.public_key(), guard);
            Ok(())
        }
    }
}

/// The guard installed for `public_key`, if any.
pub fn installed(public_key: impl AsRef<[u8]>) -> Option<Arc<ControlGuard>> {
    let key = AgentKey::from_bytes(public_key.as_ref()).ok()?;
    crate::sync::lock(&GUARDS).get(&key).map(Arc::clone)
}

/// Installs `guard` unless one is already installed for its key, which is returned instead.
fn install_or_existing(guard: Arc<ControlGuard>) -> Result<Arc<ControlGuard>> {
    let mut guards = crate::sync::lock(&GUARDS);
    if let Some(existing) = guards.get(&guard.public_key()) {
        return Ok(Arc::clone(existing));
    }
    ensure!(
        guards.len() < MAX_GUARDS,
        "too many signing keys in one process"
    );
    guards.insert(guard.public_key(), Arc::clone(&guard));
    Ok(guard)
}

/// The store of `public_key` on `network` in the agent folder, moved there from an earlier
/// version's location first: the `PARTY_AGENT` one when it is this key's.
fn find_store(
    network: agent_control::Network,
    public_key: &[u8],
    env: &ControlEnv,
) -> Result<Option<ControlStore>> {
    let is_composite = public_key.len() == agent_control::COMPOSITE_P384_MLDSA65_KEY_LEN;
    let party = env
        .party
        .as_deref()
        .and_then(|p| PartyId::parse(p.trim()).ok())
        .filter(|p| is_composite || verify_party_key(p, public_key));
    match party {
        Some(party) => {
            let store = ControlStore::locate(env, network, &party)?;
            Ok(store.exists()?.then_some(store))
        }
        None => match ControlStore::locate_for_key(env, network, public_key)? {
            Some(store) if store.exists()? => Ok(Some(store)),
            _ => Ok(None),
        },
    }
}

/// Refuses when the agent folder of `env`, or an earlier version's location, holds a
/// store of `public_key` on any network: that agent is linked or linking.
fn refuse_with_control_store(public_key: &[u8], env: &ControlEnv) -> Result<()> {
    let refuse = |dir: &std::path::Path| {
        anyhow!(
            "signing refused: this key has a control store in {}; the sign command is \
             refused for a linked agent",
            dir.display()
        )
    };
    if let Some(handle) = crate::store::installed() {
        let scope = handle.scope().clone();
        let (Ok(network), Ok(party)) = (agent_control::Network::parse(scope.network()), PartyId::parse(scope.party())) else {
            return Ok(());
        };
        let store = ControlStore::in_store(handle, network, &party);
        let linked = store.exists().context("signing refused: the control store cannot be checked")?;
        return if linked { Err(refuse(store.dir())) } else { Ok(()) };
    }
    let is_composite = public_key.len() == agent_control::COMPOSITE_P384_MLDSA65_KEY_LEN;
    if let Ok(base) = env.base() {
        let party = ControlStore::stored_party_in(&base)
            .context("signing refused: the control directory cannot be checked")?;
        if party.is_some_and(|party| is_composite || verify_party_key(&party, public_key)) {
            return Err(refuse(&base.join(crate::control_store::CONTROL_DIR)));
        }
    }
    for network in [agent_control::Network::Devnet, agent_control::Network::Mainnet] {
        if let Some(legacy) = env.legacy_base() {
            let found = ControlStore::find_legacy(&legacy, network, public_key)
                .context("signing refused: the control directory cannot be checked")?;
            if let Some(store) = found
                && store.exists().context("signing refused: the control directory cannot be checked")?
            {
                return Err(refuse(store.dir()));
            }
        }
    }
    Ok(())
}

/// The guard for a key no guard is installed for: linked when its store holds a log.
/// With the linked marker set, a missing, unloadable or older store is refused.
pub fn discover(public_key: impl Into<AgentKey>, env: &ControlEnv) -> Result<ControlGuard> {
    let public_key = public_key.into();
    let marker = if env.marker_covers(public_key.as_bytes()) {
        env.marker()?
    } else {
        None
    };
    let Some(marker) = marker else {
        let ChainNetwork::Mapped(network) = env.network() else {
            return Ok(ControlGuard::unlinked(public_key));
        };
        if env.base().is_err() {
            return Ok(ControlGuard::unlinked(public_key));
        }
        return match find_store(network, public_key.as_bytes(), env)? {
            Some(store) if store.snapshot()?.is_some() => ControlGuard::load(store, public_key, None),
            _ => Ok(ControlGuard::unlinked(public_key)),
        };
    };
    let network = match env.network() {
        ChainNetwork::Mapped(network) => network,
        ChainNetwork::Unset => {
            bail!("refusing to sign: {MARKER_ENV} is set but {CHAIN_ENV} is not")
        }
        ChainNetwork::Unmapped(chain) => {
            bail!("refusing to sign: {MARKER_ENV} is set but {CHAIN_ENV}={chain} is not a control network")
        }
    };
    ensure!(
        network == marker.network,
        "refusing to sign: {MARKER_ENV} names {} but {CHAIN_ENV} is {network}",
        marker.network
    );
    let base = env.base().context("refusing to sign: no control directory")?;
    let store = find_store(network, public_key.as_bytes(), env)?.ok_or_else(|| {
        anyhow!(
            "refusing to sign: this agent is linked ({MARKER_ENV}={marker}) but its control \
             store under {} is missing: run `cloud-agent control restore`",
            base.display()
        )
    })?;
    ControlGuard::load(store, public_key, Some(&marker)).context("refusing to sign")
}

/// The signer for `key`, under the guard installed for it, else the one [`discover`] finds.
pub fn resolve(key: impl IntoSealedPartyKey) -> Result<AgentSigner> {
    resolve_with(key, &ControlEnv::from_process())
}

/// [`resolve`] with explicit control settings instead of the process environment.
pub fn resolve_with(key: impl IntoSealedPartyKey, env: &ControlEnv) -> Result<AgentSigner> {
    let key = key.to_sealed_party_key();
    let public_key = use_key(&key, None)?.public_key;
    let guard = match installed(&public_key) {
        Some(guard) => guard,
        None => install_or_existing(Arc::new(discover(public_key.clone(), env)?))?,
    };
    Ok(AgentSigner {
        backend: SignerBackend::Local(key),
        public_key,
        guard,
    })
}

/// [`resolve_with`] for a remote P-384 KMS/HSM signer.
pub fn resolve_remote_p384_with(
    remote: Arc<dyn RemoteP384Signer>,
    env: &ControlEnv,
) -> Result<AgentSigner> {
    let validated = Arc::new(ValidatedRemoteP384::new(remote)?);
    let public_key = AgentKey::EcP384(validated.spki);
    let backend = SignerBackend::RemoteP384(validated);
    let guard = match installed(&public_key) {
        Some(guard) => guard,
        None => install_or_existing(Arc::new(discover(public_key.clone(), env)?))?,
    };
    Ok(AgentSigner {
        backend,
        public_key,
        guard,
    })
}

/// The quote signer for `quote_key`, under the guard of the agent key.
pub fn resolve_quote(
    quote_key: &AtomicQuoteKey,
    agent_key: impl IntoSealedPartyKey,
) -> Result<QuoteSigner> {
    Ok(QuoteSigner::new(
        quote_key.clone(),
        Arc::clone(resolve(agent_key)?.guard()),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secret::Secret;

    /// The key of the tests that compare the signer with the code it replaced, made at run time.
    static SEED: std::sync::LazyLock<[u8; 32]> =
        std::sync::LazyLock::new(|| test_keys::seed32("agent_logic.signer.tests.seed"));

    fn signer_for(seed: [u8; 32]) -> AgentSigner {
        resolve(&Secret::seal(&mut { seed }).unwrap()).unwrap()
    }

    async fn unrestricted(signer: &AgentSigner) -> Authorization {
        signer.authorize(&[]).await.unwrap()
    }

    /// The JWT builder as it was before the seam.
    fn legacy_jwt(
        party_id: &str,
        role: &str,
        seed: &[u8; 32],
        ttl_secs: u64,
        node_name: Option<&str>,
        venue_branch: Option<&str>,
        now: u64,
    ) -> String {
        let mut claims = serde_json::json!({
            "sub": party_id,
            "exp": now.saturating_add(ttl_secs),
            "iat": now,
            "role": role,
        });
        if let Some(obj) = claims.as_object_mut() {
            if let Some(nn) = node_name {
                obj.insert(
                    "node_name".to_string(),
                    serde_json::Value::String(nn.to_string()),
                );
            }
            if let Some(branch) = venue_branch.filter(|b| !b.is_empty()) {
                obj.insert(
                    "venue_branch".to_string(),
                    serde_json::Value::String(branch.to_string()),
                );
            }
        }
        let signing_key = SigningKey::from_bytes(seed);
        let public_key = signing_key.verifying_key();
        let header = serde_json::json!({
            "typ": "JWT",
            "alg": "EdDSA",
            "jwk": {"kty": "OKP", "crv": "Ed25519", "x": URL_SAFE_NO_PAD.encode(public_key.as_bytes())}
        });
        let header_b64 = URL_SAFE_NO_PAD.encode(serde_json::to_string(&header).unwrap().as_bytes());
        let claims_b64 = URL_SAFE_NO_PAD.encode(serde_json::to_string(&claims).unwrap().as_bytes());
        let signing_input = format!("{header_b64}.{claims_b64}");
        let signature = signing_key.sign(signing_input.as_bytes());
        format!(
            "{signing_input}.{}",
            URL_SAFE_NO_PAD.encode(signature.to_bytes())
        )
    }

    /// The transaction-hash signer as it was before the seam.
    fn legacy_sign_hash(seed: &[u8; 32], hash: &[u8]) -> String {
        STANDARD.encode(SigningKey::from_bytes(seed).sign(hash).to_bytes())
    }

    /// A Canton SHA-256 multihash of the digest `[fill; 32]`.
    fn multihash(fill: u8) -> [u8; ONBOARDING_MULTIHASH_LEN] {
        let mut out = [fill; ONBOARDING_MULTIHASH_LEN];
        out[..2].copy_from_slice(&MULTIHASH_SHA256_PREFIX);
        out
    }

    fn iat_of(jwt: &str) -> u64 {
        let claims = jwt.split('.').nth(1).unwrap();
        let claims: serde_json::Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(claims).unwrap()).unwrap();
        claims["iat"].as_u64().unwrap()
    }

    fn assert_same(new: &MessageSignatureData, old: &MessageSignatureData) {
        assert_eq!(new.signature_b64, old.signature_b64);
        assert_eq!(new.public_key_b64url, old.public_key_b64url);
        assert_eq!(new.signing_scheme, old.signing_scheme);
    }

    /// One canonical per request kind, from the builders the agent uses.
    fn request_canonicals() -> Vec<(RequestKind, Vec<u8>)> {
        use message_signing::*;
        vec![
            (
                RequestKind::PrepareTransaction,
                canonical_prepare_request(
                    3,
                    &canonical_params_transfer_cc(
                        "bob::1220ab",
                        "1.5",
                        Some("memo"),
                        "cmd-1",
                        None,
                    ),
                ),
            ),
            (
                RequestKind::PrepareTransaction,
                canonical_prepare_request(
                    0,
                    &canonical_params_faucet("CC", "dso::1220", "t-1", false),
                ),
            ),
            (
                RequestKind::PrepareAtomicTransaction,
                canonical_prepare_atomic_request(&canonical_params_issue_tickets(&[
                    "t1".to_string()
                ])),
            ),
            (
                RequestKind::ExecuteTransaction,
                canonical_execute_request("tx-1", "c2ln"),
            ),
            (
                RequestKind::PreparePayFee,
                canonical_prepare_pay_fee_request("p1", "dvp"),
            ),
            (
                RequestKind::ExecutePayFee,
                canonical_execute_pay_fee_request("p1", "dvp", "[]", "s1"),
            ),
            (
                RequestKind::RegisterAgent,
                canonical_register_agent("pk", Some("AGT-code")),
            ),
            (
                RequestKind::GetOnboardingStatus,
                canonical_get_onboarding_status("pk"),
            ),
            (
                RequestKind::SubmitOnboardingSignature,
                canonical_submit_onboarding_signature("pk", "c2ln"),
            ),
        ]
    }

    #[tokio::test]
    async fn unlinked_signer_reproduces_todays_bytes() {
        let signer = signer_for(*SEED);
        let auth = unrestricted(&signer).await;

        // JWTs, with and without the optional claims, and through the auth.rs wrappers.
        let now = 1_763_800_000;
        for (node, branch) in [
            (None, None),
            (Some("node-1"), Some("lp")),
            (Some("node-1"), Some("")),
        ] {
            let req = JwtRequest {
                sub: "agent::1220ab",
                role: "agent",
                ttl_secs: 3600,
                node_name: node,
                venue_branch: branch,
            };
            assert_eq!(
                signer.sign_jwt_at(&req, now).unwrap(),
                legacy_jwt("agent::1220ab", "agent", &SEED, 3600, node, branch, now)
            );
        }
        let wrapped = crate::auth::generate_jwt_with_branch(
            "p::1",
            "trader",
            &SEED,
            60,
            Some("n"),
            Some("agent"),
        )
        .unwrap();
        assert_eq!(
            wrapped,
            legacy_jwt(
                "p::1",
                "trader",
                &SEED,
                60,
                Some("n"),
                Some("agent"),
                iat_of(&wrapped)
            )
        );
        let wrapped = crate::auth::generate_jwt("p::1", "trader", &SEED, 60, None).unwrap();
        assert_eq!(
            wrapped,
            legacy_jwt("p::1", "trader", &SEED, 60, None, None, iat_of(&wrapped))
        );

        // Request signatures, one per kind.
        for (kind, canonical) in request_canonicals() {
            assert_eq!(RequestKind::of(&canonical), Some(kind));
            assert_same(
                &signer.sign_request(&canonical).unwrap(),
                &message_signing::sign_canonical(&SEED, &canonical),
            );
        }

        // Fee consents.
        let tx = FeeConsent::Transaction {
            party_id: "agent::1220ab",
            transaction_id: "tx-1",
            fees_json: "[{\"amount\":\"1\"}]",
        };
        let old = message_signing::sign_canonical(
            &SEED,
            &message_signing::canonical_tx_fees_authorization(
                "agent::1220ab",
                "tx-1",
                "[{\"amount\":\"1\"}]",
            ),
        );
        assert_same(&signer.sign_fee_consent(&auth, &tx).unwrap(), &old);
        let pay = FeeConsent::PayFee {
            party_id: "agent::1220ab",
            session_id: "s1",
            proposal_id: "p1",
            fee_type: "dvp",
            fees_json: "[]",
        };
        let old = message_signing::sign_canonical(
            &SEED,
            &message_signing::canonical_pay_fee_authorization(
                "agent::1220ab",
                "s1",
                "p1",
                "dvp",
                "[]",
            ),
        );
        assert_same(&signer.sign_fee_consent(&auth, &pay).unwrap(), &old);

        // Orders: the same canonical JSON and signature as before.
        let order = OrderToSign {
            market_id: "BTC-USD",
            order_type: "bid",
            price: "100.50",
            quantity: "1.0",
            nonce: 1_763_800_000_123,
        };
        let signed = signer.sign_order(&order).unwrap();
        let mut fields = BTreeMap::new();
        fields.insert(
            "market_id",
            serde_json::Value::String("BTC-USD".to_string()),
        );
        fields.insert("nonce", serde_json::json!(1_763_800_000_123u64));
        fields.insert("order_type", serde_json::Value::String("bid".to_string()));
        fields.insert("placed_by", serde_json::Value::String("agent".to_string()));
        fields.insert("price", serde_json::Value::String("100.50".to_string()));
        fields.insert("quantity", serde_json::Value::String("1.0".to_string()));
        let old_data = serde_json::to_vec(&fields).unwrap();
        assert_eq!(signed.signed_data, old_data);
        assert_eq!(
            signed.signature,
            crate::auth::sign_order_data(&SEED, &old_data)
        );
        assert!(crate::auth::verify_order_signature_with_agent_key(
            &signer.public_key(),
            &signed.signed_data,
            &signed.signature
        ));

        // Transaction hashes, computed locally.
        let hash = [0x5au8; 32];
        let expected = legacy_sign_hash(&SEED, &hash);
        assert_eq!(
            signer
                .sign_transaction(&auth, &TxHash::for_tests(hash).unwrap())
                .unwrap(),
            expected
        );

        // The onboarding multihash and the `sign` command.
        let multihash = multihash(0x12);
        assert_eq!(
            signer.sign_onboarding_multihash(&multihash).unwrap(),
            legacy_sign_hash(&SEED, &multihash)
        );
        assert_eq!(
            signer.sign_raw_cli(b"hello").unwrap(),
            legacy_sign_hash(&SEED, b"hello")
        );
        assert_eq!(
            signer.public_key(),
            AgentKey::Ed25519(SigningKey::from_bytes(&SEED).verifying_key().to_bytes())
        );
    }

    #[test]
    fn a_hash_to_sign_comes_only_from_an_accepted_matching_verification() {
        use agent_control::tx_verifier::{Coverage, RefusalKind};
        let verification = |accepted: bool, hash: [u8; 32], check: HashCheck, refusal: Option<RefusalKind>| {
            VerificationResult {
                accepted,
                computed_hash: hash,
                summary: String::new(),
                warnings: Vec::new(),
                rejection_reason: None,
                refusal,
                burn_holding_cids: Vec::new(),
                hash_check: check,
                coverage: Coverage::Fields,
                would_refuse: Vec::new(),
                packages: Default::default(),
            }
        };
        let own = [0x5au8; 32];
        let signed = TxHash::from_verification(&verification(true, own, HashCheck::Match, None)).unwrap();
        assert_eq!(signed.bytes(), &own);
        let mismatch = HashCheck::Mismatch { server_hex: hex::encode([9u8; 32]), computed_hex: hex::encode(own) };
        let uncomputed = HashCheck::Uncomputed { reason: "no transaction".into() };
        for (v, why) in [
            (verification(false, own, HashCheck::Match, Some(RefusalKind::Field)), "not accepted"),
            (verification(false, own, HashCheck::Match, None), "not accepted"),
            (verification(true, own, HashCheck::Match, Some(RefusalKind::Structure)), "not accepted"),
            (verification(true, own, mismatch, None), "does not match"),
            (verification(true, own, uncomputed, None), "does not match"),
            (verification(true, [0u8; 32], HashCheck::Match, None), "32 non-zero bytes"),
        ] {
            let err = TxHash::from_verification(&v).unwrap_err().to_string();
            assert!(err.starts_with("signing refused: ") && err.contains(why), "{v:?}: {err}");
        }
    }

    #[tokio::test]
    async fn sign_transaction_requires_32_non_zero_bytes() {
        let signer = signer_for(test_keys::seed32("agent_logic.signer.tests.tx_hash_non_zero"));
        let auth = unrestricted(&signer).await;
        let err = TxHash::for_tests([0u8; 32]).unwrap_err().to_string();
        assert!(err.contains("32 non-zero bytes"), "{err}");
        // A hash built without the constructor is checked again before signing.
        let err = signer
            .sign_transaction(&auth, &TxHash([0u8; 32]))
            .unwrap_err()
            .to_string();
        assert!(err.contains("32 non-zero bytes"), "{err}");
        assert!(!signer.guard().strict());
        assert!(
            signer
                .sign_transaction(&auth, &TxHash::for_tests([1u8; 32]).unwrap())
                .is_ok()
        );
    }

    #[tokio::test]
    async fn requests_are_an_allowlist_and_never_fee_authorizations() {
        let signer = signer_for(test_keys::seed32("agent_logic.signer.tests.request_allowlist"));
        let fee_canonicals = [
            message_signing::canonical_tx_fees_authorization("p", "tx-1", "[]"),
            message_signing::canonical_pay_fee_authorization("p", "s1", "p1", "dvp", "[]"),
            message_signing::canonical_off_chain_authorization("p", "n1", "kind", "ext", "[]"),
        ];
        for canonical in &fee_canonicals {
            let err = signer.sign_request(canonical).err().unwrap().to_string();
            assert!(err.contains("not a request"), "{err}");
        }
        let foreign: [&[u8]; 8] = [
            b"",
            b"hello",
            b"msg_type=RegisterAgent",
            b"msg_type=RegisterAgentX\npublic_key=pk\n",
            b"xmsg_type=RegisterAgent\npublic_key=pk\n",
            b"msg_type=PrepareTransactionResponse\ntransaction_id=t\n",
            b"msg_type=ExecuteTransactionResponse\nsuccess=true\n",
            b"msg_type=silvana.agent.control.v1\nseq=1\n",
        ];
        for canonical in foreign {
            assert!(
                signer.sign_request(canonical).is_err(),
                "{}",
                String::from_utf8_lossy(canonical)
            );
        }
        // Fee consents pass only as their own intent, and requests never do.
        let auth = unrestricted(&signer).await;
        let consent = FeeConsent::Transaction {
            party_id: "p",
            transaction_id: "t",
            fees_json: "[]",
        };
        for canonical in &fee_canonicals[..2] {
            assert!(
                signer
                    .guard()
                    .check(&SigningIntent::FeeConsent {
                        canonical,
                        authorization: &auth,
                        consent: &consent,
                        server_signature: None,
                    })
                    .is_ok()
            );
        }
        for canonical in [&fee_canonicals[2], &request_canonicals()[0].1] {
            let err = signer
                .guard()
                .check(&SigningIntent::FeeConsent {
                    canonical,
                    authorization: &auth,
                    consent: &consent,
                    server_signature: None,
                })
                .unwrap_err();
            assert!(err.to_string().contains("not a fee authorization"), "{err}");
        }
    }

    #[tokio::test]
    async fn the_onboarding_multihash_is_34_bytes_of_sha256_multihash() {
        let signer = signer_for(test_keys::seed32("agent_logic.signer.tests.onboarding_multihash"));
        for len in [0usize, 2, 32, 33, 35, 64] {
            let mut bytes = vec![0x12u8; len];
            if let Some(length) = bytes.get_mut(1) {
                *length = 0x20;
            }
            let err = signer
                .sign_onboarding_multihash(&bytes)
                .unwrap_err()
                .to_string();
            assert!(err.contains("must be 34 bytes"), "{len}: {err}");
        }
        // 34 bytes, but not a SHA-256 multihash: a raw 32-byte hash behind two other bytes.
        for prefix in [[0x12, 0x12], [0x20, 0x12], [0x00, 0x00], [0x1b, 0x20], [0x12, 0x40]] {
            let mut bytes = multihash(0x33);
            bytes[..2].copy_from_slice(&prefix);
            let err = signer
                .sign_onboarding_multihash(&bytes)
                .unwrap_err()
                .to_string();
            assert!(err.contains("must start with 0x12 0x20"), "{prefix:?}: {err}");
        }
        assert!(signer.sign_onboarding_multihash(&multihash(0x12)).is_ok());
        assert!(signer.sign_onboarding_multihash(&multihash(0x00)).is_ok());
        // A topology transaction hash is checked the same way, before the key is looked at.
        let mut raw = multihash(0x33);
        raw[..2].copy_from_slice(&[0x12, 0x12]);
        for (bytes, expected) in [
            (&raw[..], "must start with 0x12 0x20"),
            (&raw[2..], "must be 34 bytes, got 32"),
            (&multihash(0x33)[..], "requires a composite"),
        ] {
            let err = signer.sign_topology_tx_hash(bytes, true, true).unwrap_err().to_string();
            assert!(err.contains(expected), "{expected}: {err}");
        }
    }

    #[tokio::test]
    async fn raw_cli_refuses_what_other_intents_sign() {
        let signer = signer_for(test_keys::seed32("agent_logic.signer.tests.raw_cli"));
        let env = ControlEnv { control_dir: Some(temp_base("raw-cli").into_os_string()), ..ControlEnv::default() };
        let control = b"scheme=silvana.agent.control.v1\nnetwork=devnet\n".to_vec();
        let jwt_input = jwt::signing_input(&signer.public_key(), &JwtRequest { sub: "a::1220ab", role: "agent", ttl_secs: 60, node_name: None, venue_branch: None }, 1).unwrap();
        for (bytes, expected) in [
            (vec![7u8; 32], "transaction hash"),
            (control, "control document"),
            (b"scheme=silvana.agent.policy.v1\n".to_vec(), "control document"),
            (b"msg_type=PrepareTransactionRequest\nx=1\n".to_vec(), "request or authorization"),
            (b"msg_type=anything".to_vec(), "request or authorization"),
            (jwt_input.into_bytes(), "JWT"),
            (b"eyJhbGciOi.e30".to_vec(), "JWT"),
        ] {
            let err = signer.sign_raw_cli_with(&bytes, &env).unwrap_err().to_string();
            assert!(err.contains(expected), "{expected}: {err}");
        }
        // Other bytes sign as before; the multihash command keeps its 34 bytes.
        for bytes in [&b"hello"[..], &[7u8; 31], &[7u8; 33], b"eyJ-no-dot", b"scheme=other"] {
            assert!(signer.sign_raw_cli_with(bytes, &env).is_ok(), "{bytes:?}");
        }
        let multihash = STANDARD.encode(multihash(0x12));
        assert!(crate::sign::sign_multihash(&signer, &multihash).is_ok());
    }

    #[tokio::test]
    async fn raw_cli_is_refused_when_the_default_control_dir_holds_this_keys_store() {
        // A shell without the agent's env: no marker, no chain, so the guard reads unlinked.
        let seed = test_keys::seed32("agent_logic.signer.tests.raw_cli_store");
        let (base, store, _) = stored_chain(seed, 1, "raw-cli-store").await;
        let signer = signer_with(seed, ControlGuard::unlinked(public(seed)));
        let env = ControlEnv { control_dir: Some(base.clone().into_os_string()), ..ControlEnv::default() };
        let err = signer.sign_raw_cli_with(b"hello", &env).unwrap_err().to_string();
        assert!(err.contains("control store") && err.contains("refused for a linked agent"), "{err}");
        // A pending first entry counts too; another key's store does not.
        std::fs::remove_dir_all(store.dir()).unwrap();
        assert!(signer.sign_raw_cli_with(b"hello", &env).is_ok());
        let party = party_for(seed, "agent-1").unwrap();
        let mut chain = TestChain::new(seed, &party, Network::Mainnet).unwrap();
        let link = chain.link_pending(0x21).unwrap();
        let mainnet = ControlStore::open(&base, Network::Mainnet, &party);
        let lock = mainnet.lock().await.unwrap();
        mainnet.record_pending(&lock, &chain.push(&link).unwrap(), None, 1).unwrap();
        drop(lock);
        assert!(signer.sign_raw_cli_with(b"hello", &env).unwrap_err().to_string().contains("control store"));
        let other = signer_for(test_keys::seed32("agent_logic.signer.tests.raw_cli_store_other"));
        assert!(other.sign_raw_cli_with(b"hello", &env).is_ok());
        // No control directory at all: nothing to find.
        assert!(signer.sign_raw_cli_with(b"hello", &ControlEnv::default()).is_ok());
    }

    #[tokio::test]
    async fn jwt_and_order_intents_sign_only_their_own_shape() {
        let signer = signer_for(test_keys::seed32("agent_logic.signer.tests.jwt_shape"));
        for input in [&b"abc"[..], b"a.b.c", b"e30.e30"] {
            assert!(signer.guard().check(&SigningIntent::Jwt(input)).is_err());
        }
        // A token carrying another key's jwk is refused.
        let other = signer_for(test_keys::seed32("agent_logic.signer.tests.jwt_shape_other"));
        let req = JwtRequest {
            sub: "p",
            role: "agent",
            ttl_secs: 60,
            node_name: None,
            venue_branch: None,
        };
        let foreign = jwt::signing_input(&other.public_key(), &req, 1).unwrap();
        assert!(
            signer
                .guard()
                .check(&SigningIntent::Jwt(foreign.as_bytes()))
                .is_err()
        );
        let own = jwt::signing_input(&signer.public_key(), &req, 1).unwrap();
        assert!(
            signer
                .guard()
                .check(&SigningIntent::Jwt(own.as_bytes()))
                .is_ok()
        );
        for data in [&b"{\"nonce\":1}"[..], b"[]", b"{\"market_id\":\"x\""] {
            assert!(signer.guard().check(&SigningIntent::Order(data)).is_err());
        }
    }

    #[tokio::test]
    async fn an_authorization_works_only_with_its_own_guard() {
        let signer = signer_for(test_keys::seed32("agent_logic.signer.tests.authorization_own"));
        let other = signer_for(test_keys::seed32("agent_logic.signer.tests.authorization_other"));
        let foreign = unrestricted(&other).await;
        assert!(foreign.is_unrestricted());
        let err = signer
            .sign_transaction(&foreign, &TxHash::for_tests([1u8; 32]).unwrap())
            .unwrap_err();
        assert!(err.to_string().contains("another key"), "{err}");
        let consent = FeeConsent::Transaction {
            party_id: "p",
            transaction_id: "t",
            fees_json: "[]",
        };
        assert!(signer.sign_fee_consent(&foreign, &consent).is_err());
        signer.release(unrestricted(&signer).await).await;
    }

    #[test]
    fn one_guard_per_key_and_install_refuses_another() {
        let seed = test_keys::seed32("agent_logic.signer.tests.one_guard_per_key");
        let a = signer_for(seed);
        let b = signer_for(seed);
        assert!(Arc::ptr_eq(a.guard(), b.guard()));
        assert!(install(Arc::clone(a.guard())).is_ok());
        let err = install(Arc::new(ControlGuard::unlinked(a.public_key()))).unwrap_err();
        assert!(err.to_string().contains("already installed"), "{err}");
        let fresh = Arc::new(ControlGuard::unlinked(public(test_keys::seed32("agent_logic.signer.tests.fresh_guard"))));
        assert!(install(Arc::clone(&fresh)).is_ok());
        assert!(!fresh.is_linked() && !fresh.strict());
    }

    #[test]
    fn a_key_that_cannot_be_opened_is_an_error() {
        let err = resolve(&Secret::corrupt_for_tests()).unwrap_err();
        assert_eq!(err.to_string(), "sealed secret is corrupt");
        let corrupt = AgentSigner::corrupt_for_tests();
        let err = corrupt.sign_raw_cli(b"x").unwrap_err();
        assert_eq!(err.to_string(), "sealed secret is corrupt");
        // The rules run before the key is opened.
        let err = corrupt
            .sign_request(b"msg_type=TxFeesAuthorization\nparty_id=p\n")
            .err()
            .unwrap();
        assert!(err.to_string().contains("not a request"), "{err}");
        let from_b58 = AgentSigner::from_private_key(&bs58::encode(*SEED).into_string()).unwrap();
        assert_eq!(from_b58.public_key(), signer_for(*SEED).public_key());
    }

    #[tokio::test]
    async fn the_anonymous_signer_holds_no_key_and_signs_nothing() {
        let anonymous = AgentSigner::anonymous().unwrap();
        assert_eq!(anonymous.public_key(), AgentKey::Ed25519(ed25519_dalek::VerifyingKey::default().to_bytes()));
        assert_eq!(anonymous.key_spec(), PartyKeySpec::Ed25519);
        assert!(!anonymous.is_remote() && !anonymous.has_root_private_keys());
        let refused = |err: Option<anyhow::Error>| {
            let err = format!("{:#}", err.unwrap());
            assert!(err.contains("holds no key"), "{err}");
        };
        refused(anonymous.sign_raw_cli(b"hello").err());
        refused(anonymous.sign_request(&request_canonicals()[0].1).err());
        refused(anonymous.sign_onboarding_multihash(&multihash(7)).err());
        let req = JwtRequest { sub: "p::1220ab", role: "agent", ttl_secs: 60, node_name: None, venue_branch: None };
        refused(anonymous.sign_jwt(&req).err());
        let order = OrderToSign { market_id: "CC-USDC", order_type: "bid", price: "1.0", quantity: "1.0", nonce: 1 };
        refused(anonymous.sign_order(&order).err());
        let auth = unrestricted(&anonymous).await;
        let hash = TxHash::for_tests(test_keys::dummy::<32>("tx_hash")).unwrap();
        refused(anonymous.sign_transaction(&auth, &hash).err());
    }

    #[tokio::test]
    async fn the_quote_signer_signs_only_its_own_quote() {
        let kf = atomic_quote::gen_keypair().unwrap();
        let key = AtomicQuoteKey::from_scalar_hex(&kf.priv_scalar_hex).unwrap();
        let agent_seed = test_keys::seed32("agent_logic.signer.tests.quote_agent");
        let quote = resolve_quote(&key, &Secret::seal(&mut { agent_seed }).unwrap()).unwrap();
        assert!(Arc::ptr_eq(quote.guard(), signer_for(agent_seed).guard()));
        let fields = |nonce| atomic_quote::CanonicalQuoteFields {
            lp: "lp::1220aa",
            provider: "provider::1220bb",
            pair: "CC/USDCx",
            base_admin: "dso::1220cc",
            base_id: "Amulet",
            quote_admin: "registry::1220dd",
            quote_instr_id: "USDCx",
            user: "u::1220ee",
            side: atomic_quote::QuoteSide::Sell,
            base_amount: rust_decimal::Decimal::new(1, 0),
            quote_amount: rust_decimal::Decimal::new(2, 0),
            quote_nonce: nonce,
            created_at_micros: 1,
            valid_until_micros: 2,
            ticket_id: "",
            lp_fees: None,
        };
        let canonical = atomic_quote::build_canonical_message(&fields("q-1")).unwrap();
        let canonical = canonical.as_str();
        let intent = QuoteIntent {
            quote_id: "q-1",
            market_id: "M",
            side: "Sell",
            base_amount: "1.0",
            quote_amount: "2.0",
            user_party: "u",
            lp_fee: None,
        };
        let signature = quote.authorize_and_sign(&intent, &fields("q-1")).await.unwrap();
        assert_eq!(
            signature,
            atomic_quote::sign_quote(&kf.priv_scalar_hex, canonical).unwrap()
        );
        assert!(atomic_quote::verify_quote(
            &signature,
            canonical,
            quote.pub_spki_hex()
        ));
        let other = QuoteIntent {
            quote_id: "q-2",
            ..intent
        };
        assert!(quote.authorize_and_sign(&other, &fields("q-1")).await.is_err());
        assert!(quote.authorize_and_sign(&intent, &fields("q-3")).await.is_err());
    }

    // ---- linked agents ----

    use crate::control_store::testing::{TestChain, party_for};
    use crate::control_store::{ControlEnv, ControlMarker, ControlStore, HEAD_FILE, LOG_FILE};
    use agent_control::Network;
    use std::path::PathBuf;

    fn temp_base(tag: &str) -> PathBuf {
        let mut bytes = [0u8; 8];
        let _ = rand::TryRng::try_fill_bytes(&mut rand::rngs::SysRng, &mut bytes);
        let dir = std::env::temp_dir().join(format!("signer-{tag}-{}", hex::encode(bytes)));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn public(seed: [u8; 32]) -> [u8; 32] {
        SigningKey::from_bytes(&seed).verifying_key().to_bytes()
    }

    /// A store under a fresh base holding the first `n` entries of a test chain.
    async fn stored_chain(seed: [u8; 32], n: usize, tag: &str) -> (PathBuf, ControlStore, TestChain) {
        let party = party_for(seed, "agent-1").unwrap();
        let base = temp_base(tag);
        let store = ControlStore::open(&base, Network::Devnet, &party);
        let chain = TestChain::build(seed, &party, Network::Devnet, n).unwrap();
        let lock = store.lock().await.unwrap();
        store.append(&lock, &chain.entries, &[]).unwrap();
        (base, store, chain)
    }

    fn signer_with(seed: [u8; 32], guard: ControlGuard) -> AgentSigner {
        AgentSigner {
            backend: SignerBackend::Local(SealedPartyKey::seal_ed25519(&mut { seed }).unwrap()),
            public_key: AgentKey::Ed25519(SigningKey::from_bytes(&seed).verifying_key().to_bytes()),
            guard: Arc::new(guard),
        }
    }

    async fn linked_signer(seed: [u8; 32], n: usize, tag: &str) -> (AgentSigner, ControlStore, TestChain) {
        let (_, store, chain) = stored_chain(seed, n, tag).await;
        let guard = ControlGuard::load(store.clone(), public(seed), None).unwrap();
        (signer_with(seed, guard), store, chain)
    }

    fn claims_of(jwt: &str) -> serde_json::Value {
        let claims = jwt.split('.').nth(1).unwrap();
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(claims).unwrap()).unwrap()
    }

    #[tokio::test]
    async fn a_linked_guard_refuses_every_bypass() {
        let (signer, _, chain) = linked_signer(test_keys::seed32("agent_logic.signer.tests.bypass"), 2, "bypass").await;
        let guard = signer.guard();
        assert!(guard.is_linked() && guard.strict());
        assert_eq!(guard.head(), chain.state.head());
        let auth = unrestricted(&signer).await;
        assert!(signer.sign_transaction(&auth, &TxHash::for_tests([1u8; 32]).unwrap()).is_ok());
        for err in [
            signer.sign_raw_cli(b"hello").unwrap_err(),
            signer.sign_onboarding_multihash(&multihash(0x12)).unwrap_err(),
        ] {
            assert!(err.to_string().contains("not allowed for a linked agent"), "{err}");
        }
        // Requests and fee consents sign as before.
        for (_, canonical) in request_canonicals() {
            assert!(signer.sign_request(&canonical).is_ok());
        }
        let consent = FeeConsent::Transaction { party_id: "p", transaction_id: "t", fees_json: "[]" };
        assert!(signer.sign_fee_consent(&auth, &consent).is_ok());
    }

    #[tokio::test]
    async fn receipts_and_head_claims_sign_only_this_agents_crate_documents() {
        use agent_control::{
            CodeSource, Hash32, HeadClaim, Receipt, ReceiptOutcome, ReceiptSubject, UtcTime,
            verify_ed25519_strict,
        };
        let seed = test_keys::seed32("agent_logic.signer.tests.receipt");
        let (signer, _, chain) = linked_signer(seed, 1, "receipt").await;
        let at = UtcTime::from_unix_secs(1_795_000_600).unwrap();
        let claim = HeadClaim::for_state(&chain.state, at);
        let signature = signer.sign_head_claim(&claim).unwrap();
        verify_ed25519_strict(&public(seed), &claim.encode().unwrap(), &signature).unwrap();
        let stale = HeadClaim { head: None, ..claim.clone() };
        assert!(signer.sign_head_claim(&stale).unwrap_err().to_string().contains("not the accepted head"));
        let receipt = Receipt {
            network: Network::Devnet,
            agent_party: chain.state.agent_party().clone(),
            agent_key: AgentKey::Ed25519(public(seed)),
            subject: ReceiptSubject::Policy(Hash32([7; 32])),
            subject_hash: Hash32([7; 32]),
            outcome: ReceiptOutcome::Refused,
            update_id: None,
            reason_code: Some(4117),
            code_source: Some(CodeSource::Agent),
            log_seq: 1,
            issued_at: at,
        };
        let signature = signer.sign_receipt(&receipt).unwrap();
        verify_ed25519_strict(&public(seed), &receipt.encode().unwrap(), &signature).unwrap();
        let ahead = Receipt { log_seq: 2, ..receipt.clone() };
        assert!(signer.sign_receipt(&ahead).unwrap_err().to_string().contains("beyond the accepted head"));
        let foreign = Receipt { agent_key: AgentKey::Ed25519(public(test_keys::seed32("agent_logic.signer.tests.receipt_foreign"))), ..receipt.clone() };
        assert!(signer.sign_receipt(&foreign).is_err());
        // An unlinked agent claims only an empty log and signs no receipt.
        let unlinked_seed = test_keys::seed32("agent_logic.signer.tests.receipt_unlinked");
        let unlinked = signer_for(unlinked_seed);
        let mut empty = HeadClaim::for_state(&chain.state, at);
        empty.agent_key = AgentKey::Ed25519(public(unlinked_seed));
        assert!(unlinked.sign_head_claim(&empty).is_err());
        empty.head = None;
        assert!(unlinked.sign_head_claim(&empty).is_ok());
        let theirs = Receipt { agent_key: AgentKey::Ed25519(public(unlinked_seed)), ..receipt };
        assert!(unlinked.sign_receipt(&theirs).unwrap_err().to_string().contains("only a linked agent"));
    }

    #[tokio::test]
    async fn a_v2_receipt_signs_only_for_an_executed_command_of_this_agent() {
        use agent_control::{
            Amount, AnyReceipt, Hash32, PartyId, Receipt, ReceiptOutcome, ReceiptSubject, SwapReceipt, SwapResult,
            Token, UtcTime, Uuid7, verify_ed25519_strict,
        };
        let seed = test_keys::seed32("agent_logic.signer.tests.receipt_v2");
        let (signer, _, chain) = linked_signer(seed, 1, "receipt-v2").await;
        let at = UtcTime::from_unix_secs(1_795_000_600).unwrap();
        let receipt = Receipt {
            network: Network::Devnet,
            agent_party: chain.state.agent_party().clone(),
            agent_key: AgentKey::Ed25519(public(seed)),
            subject: ReceiptSubject::Command(Uuid7::parse("01890a5d-ac96-774b-bcce-b302099a8057").unwrap()),
            subject_hash: Hash32([7; 32]),
            outcome: ReceiptOutcome::Executed,
            update_id: Some(Token::parse("1220update").unwrap()),
            reason_code: None,
            code_source: None,
            log_seq: 1,
            issued_at: at,
        };
        let result = SwapResult {
            quote_id: Token::parse("q-1").unwrap(),
            lp: PartyId::parse(&format!("lp::1220{}", "ab".repeat(32))).unwrap(),
            sold: Amount::parse("10").unwrap(),
            received: Amount::parse("2.5").unwrap(),
            fee_cc: Amount::parse("0").unwrap(),
        };
        let v2 = AnyReceipt::V2(SwapReceipt { receipt: receipt.clone(), result: result.clone() });
        let signature = signer.sign_any_receipt(&v2).unwrap();
        verify_ed25519_strict(&public(seed), &v2.encode().unwrap(), &signature).unwrap();
        // v1 goes through the same path.
        assert!(signer.sign_any_receipt(&AnyReceipt::V1(receipt.clone())).is_ok());
        // A v2 receipt of a refusal, or of a policy, does not even encode.
        let refused = Receipt {
            outcome: ReceiptOutcome::Refused,
            update_id: None,
            reason_code: Some(1106),
            code_source: Some(agent_control::CodeSource::Agent),
            ..receipt.clone()
        };
        let not_executed = AnyReceipt::V2(SwapReceipt { receipt: refused, result: result.clone() });
        assert!(signer.sign_any_receipt(&not_executed).unwrap_err().to_string().contains("does not encode"));
        // Another agent's v2 receipt is refused by the guard.
        let foreign = SwapReceipt { receipt: Receipt { agent_key: AgentKey::Ed25519(public(test_keys::seed32("agent_logic.signer.tests.receipt_v2_foreign"))), ..receipt }, result };
        let err = signer.sign_any_receipt(&AnyReceipt::V2(foreign)).unwrap_err();
        assert!(err.to_string().contains("another agent"), "{err}");
    }

    #[tokio::test]
    async fn a_v3_receipt_signs_only_for_an_executed_burn_of_this_agent() {
        use agent_control::{
            Amount, AnyReceipt, BurnReceipt, BurnResult, EthAddress, Hash32, Receipt,
            ReceiptOutcome, ReceiptSubject, Token, UtcTime, Uuid7, burn_request_id,
            verify_ed25519_strict,
        };
        let seed = test_keys::seed32("agent_logic.signer.tests.receipt_v3");
        let (signer, _, chain) = linked_signer(seed, 1, "receipt-v3").await;
        let id = Uuid7::parse("01890a5d-ac96-774b-bcce-b302099a8057").unwrap();
        let party = chain.state.agent_party().clone();
        let receipt = Receipt {
            network: Network::Devnet,
            agent_party: party.clone(),
            agent_key: AgentKey::Ed25519(public(seed)),
            subject: ReceiptSubject::Command(id.clone()),
            subject_hash: Hash32([7; 32]),
            outcome: ReceiptOutcome::Executed,
            update_id: Some(Token::parse("1220update").unwrap()),
            reason_code: None,
            code_source: None,
            log_seq: 1,
            issued_at: UtcTime::from_unix_secs(1_795_000_600).unwrap(),
        };
        let result = BurnResult {
            request_id: burn_request_id(Network::Devnet, &party, &id),
            attestation_cid: Some(Token::parse("00attestation").unwrap()),
            burned: Amount::parse("10.5").unwrap(),
            destination: EthAddress([0x11; 20]),
            expected_received: Some(Amount::parse("8.5").unwrap()),
        };
        let v3 = AnyReceipt::V3(BurnReceipt {
            receipt: receipt.clone(),
            result: result.clone(),
        });
        let signature = signer.sign_any_receipt(&v3).unwrap();
        verify_ed25519_strict(&public(seed), &v3.encode().unwrap(), &signature).unwrap();
        // A v3 receipt of a failure does not even encode.
        let failed = Receipt {
            outcome: ReceiptOutcome::Failed,
            update_id: None,
            reason_code: Some(1413),
            code_source: Some(agent_control::CodeSource::Agent),
            ..receipt.clone()
        };
        let not_executed = AnyReceipt::V3(BurnReceipt {
            receipt: failed,
            result: result.clone(),
        });
        assert!(
            signer
                .sign_any_receipt(&not_executed)
                .unwrap_err()
                .to_string()
                .contains("does not encode")
        );
        // Another agent's v3 receipt is refused by the guard.
        let foreign = BurnReceipt {
            receipt: Receipt {
                agent_key: AgentKey::Ed25519(public(test_keys::seed32("agent_logic.signer.tests.receipt_v3_foreign"))),
                ..receipt
            },
            result,
        };
        let err = signer
            .sign_any_receipt(&AnyReceipt::V3(foreign))
            .unwrap_err();
        assert!(err.to_string().contains("another agent"), "{err}");
    }

    #[tokio::test]
    async fn jwt_head_claims_only_when_linked() {
        let unlinked_seed = test_keys::seed32("agent_logic.signer.tests.jwt_head_unlinked");
        let unlinked = signer_for(unlinked_seed);
        let party = party_for(unlinked_seed, "agent-1").unwrap();
        let req = JwtRequest { sub: party.as_str(), role: "agent", ttl_secs: 3600, node_name: None, venue_branch: None };
        let (token, head) = unlinked.sign_jwt_with_head(&req).unwrap();
        assert_eq!(head, None);
        let claims = claims_of(&token);
        assert!(claims.get("ctl_seq").is_none() && claims.get("ctl_head").is_none(), "{claims}");

        let (linked, _, chain) = linked_signer(test_keys::seed32("agent_logic.signer.tests.jwt_head_linked"), 2, "jwt").await;
        let party = chain.state.agent_party().clone();
        let req = JwtRequest { sub: party.as_str(), ..req };
        let (token, head) = linked.sign_jwt_with_head(&req).unwrap();
        let expected = chain.state.head().unwrap();
        assert_eq!(head, Some(expected));
        let claims = claims_of(&token);
        assert!(claims["ctl_seq"].is_u64(), "{claims}");
        assert_eq!(claims["ctl_seq"].as_u64(), Some(expected.seq));
        let ctl_head = claims["ctl_head"].as_str().unwrap();
        assert_eq!(ctl_head.len(), 64);
        assert!(ctl_head.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
        assert_eq!(ctl_head, expected.hash.to_string());
        assert!(crate::auth::verify_order_signature_with_agent_key(
            &linked.public_key(),
            token.rsplit_once('.').unwrap().0.as_bytes(),
            &STANDARD.encode(URL_SAFE_NO_PAD.decode(token.rsplit('.').next().unwrap()).unwrap()),
        ));
        // A linked agent signs tokens only for its own party.
        let other = JwtRequest { sub: "someone::1220ab", ..req };
        let err = linked.sign_jwt(&other).unwrap_err();
        assert!(err.to_string().contains("only for its own party"), "{err}");
        // Control-service tokens live at most 900 s and name the control services of one network.
        for (ttl, expected_ttl) in [(3600, 900), (900, 900), (60, 60)] {
            let (token, _) = linked.sign_control_jwt(&JwtRequest { ttl_secs: ttl, ..req }, Network::Devnet).unwrap();
            let c = claims_of(&token);
            assert_eq!(c["exp"].as_u64().unwrap() - c["iat"].as_u64().unwrap(), expected_ttl);
            assert_eq!(c["ctl_seq"].as_u64(), Some(expected.seq));
            assert_eq!(c["aud"].as_str(), Some("silvana.agent.control.devnet"));
        }
        let (token, _) = linked.sign_control_jwt(&req, Network::Mainnet).unwrap();
        assert_eq!(claims_of(&token)["aud"].as_str(), Some("silvana.agent.control.mainnet"));
        assert_eq!(control_audience(Network::Devnet), format!("{}devnet", agent_control::CONTROL_TOKEN_AUDIENCE_PREFIX));
        // Every other token carries no audience, as before.
        assert!(claims_of(&linked.sign_jwt(&req).unwrap()).get("aud").is_none());
        assert!(claims_of(&unlinked.sign_jwt(&JwtRequest { sub: "x::1220ab", ..req }).unwrap()).get("aud").is_none());
        assert_eq!(control_ttl_secs(u64::MAX), CONTROL_TOKEN_MAX_TTL_SECS);
        // The guard's token path never claims a head beyond the accepted one.
        let ahead = JwtRequest { ttl_secs: 60, ..req };
        let input = jwt::signing_input_with_head(&linked.public_key(), &ahead, 1, Some(&HeadRef { seq: 3, ..expected })).unwrap();
        assert!(linked.sign(&SigningIntent::Jwt(input.as_bytes())).unwrap_err().to_string().contains("control head"));
    }

    #[tokio::test]
    async fn an_append_token_claims_only_a_head_the_store_holds() {
        use agent_control::Hash32;
        // Unlinked: the recorded pending first entry is the one head it may claim.
        let seed = test_keys::seed32("agent_logic.signer.tests.append_unlinked");
        let party = party_for(seed, "agent-1").unwrap();
        let base = temp_base("append-token");
        let store = ControlStore::open(&base, Network::Devnet, &party);
        let unlinked = signer_with(seed, ControlGuard::unlinked(public(seed)));
        let req = JwtRequest { sub: party.as_str(), role: "agent", ttl_secs: 3600, node_name: None, venue_branch: None };
        let mut chain = TestChain::new(seed, &party, Network::Devnet).unwrap();
        let link = chain.link_pending(0x21).unwrap();
        let lock = store.lock().await.unwrap();
        let unknown = HeadRef { seq: 1, hash: Hash32([9; 32]) };
        let err = unlinked.sign_control_jwt_for_head(&req, &store, &lock, &unknown).unwrap_err();
        assert!(err.to_string().contains("does not hold head seq 1"), "{err}");
        let signed = store.sign_entry(&lock, &unlinked, &link, 1).unwrap();
        let head = HeadRef { seq: signed.seq(), hash: *signed.hash() };
        let token = unlinked.sign_control_jwt_for_head(&req, &store, &lock, &head).unwrap();
        let c = claims_of(&token);
        assert_eq!(c["ctl_seq"].as_u64(), Some(1));
        assert_eq!(c["ctl_head"].as_str(), Some(head.hash.to_string().as_str()));
        assert_eq!(c["exp"].as_u64().unwrap() - c["iat"].as_u64().unwrap(), CONTROL_TOKEN_MAX_TTL_SECS);
        assert_eq!(c["aud"].as_str(), Some("silvana.agent.control.devnet"), "the store's network");
        assert!(crate::auth::verify_order_signature_with_agent_key(
            &unlinked.public_key(),
            token.rsplit_once('.').unwrap().0.as_bytes(),
            &STANDARD.encode(URL_SAFE_NO_PAD.decode(token.rsplit('.').next().unwrap()).unwrap()),
        ));
        // A head token for another network's control services, or for no service, is refused.
        let held = unlinked.held_head(&store, &lock, &head).unwrap();
        for audience in [Some("silvana.agent.control.mainnet"), Some("orderbook-devnet"), None] {
            let input = jwt::signing_input_for(&unlinked.public_key(), &JwtRequest { ttl_secs: 60, ..req }, 1, Some(&head), audience).unwrap();
            let err = unlinked.sign_under(Rules::HeldHeadToken(unlinked.guard(), &held), &SigningIntent::Jwt(input.as_bytes())).unwrap_err();
            assert!(err.to_string().contains("only for the control services of devnet"), "{audience:?}: {err}");
        }
        assert!(unlinked.sign_control_jwt(&req, Network::Devnet).unwrap().1.is_none(), "other tokens claim nothing yet");
        let other = JwtRequest { sub: "someone::1220ab", ..req };
        let err = unlinked.sign_control_jwt_for_head(&other, &store, &lock, &head).unwrap_err();
        assert!(err.to_string().contains("own party"), "{err}");
        let foreign = ControlStore::open(&temp_base("foreign"), Network::Devnet, &party_for(test_keys::seed32("agent_logic.signer.tests.append_foreign"), "agent-1").unwrap());
        let foreign_lock = foreign.lock().await.unwrap();
        let err = unlinked.sign_control_jwt_for_head(&req, &foreign, &foreign_lock, &head).unwrap_err();
        assert!(err.to_string().contains("another key"), "{err}");
        drop(lock);

        // Linked: any entry of the log, or the recorded pending next one.
        let linked_seed = test_keys::seed32("agent_logic.signer.tests.append_linked");
        let (linked, store, mut chain) = linked_signer(linked_seed, 2, "append-linked").await;
        let party = chain.state.agent_party().clone();
        let req = JwtRequest { sub: party.as_str(), ..req };
        let lock = store.lock().await.unwrap();
        for entry in chain.entries.clone() {
            let head = HeadRef { seq: entry.seq(), hash: *entry.hash() };
            let token = linked.sign_control_jwt_for_head(&req, &store, &lock, &head).unwrap();
            assert_eq!(claims_of(&token)["ctl_seq"].as_u64(), Some(entry.seq()));
        }
        let next = chain.add_pending(0x66).unwrap();
        let signed = linked.sign_control_entry(&next).unwrap();
        let ahead = HeadRef { seq: 3, hash: *signed.hash() };
        assert!(linked.sign_control_jwt_for_head(&req, &store, &lock, &ahead).is_err(), "not recorded yet");
        store.record_pending(&lock, &signed, None, 1).unwrap();
        let token = linked.sign_control_jwt_for_head(&req, &store, &lock, &ahead).unwrap();
        assert_eq!(claims_of(&token)["ctl_seq"].as_u64(), Some(3));
        let (token, head) = linked.sign_control_jwt(&req, Network::Devnet).unwrap();
        assert_eq!(head, chain.state.head());
        assert_eq!(claims_of(&token)["ctl_seq"].as_u64(), Some(2), "other tokens claim the accepted head");
        let (_, copy, _) = stored_chain(linked_seed, 2, "append-copy").await;
        let copy_lock = copy.lock().await.unwrap();
        let err = linked.sign_control_jwt_for_head(&req, &copy, &copy_lock, &ahead).unwrap_err();
        assert!(err.to_string().contains("not the one in force"), "{err}");
    }

    #[tokio::test]
    async fn sign_control_jwt_for_head_uses_active_mldsa65_session_with_zero_party_sigs() {
        let (linked, store, chain) = linked_signer(test_keys::seed32("agent_logic.signer.tests.append_session"), 2, "append-session").await;
        let party = chain.state.agent_party().clone();
        let key = linked.public_key();
        SessionManager::clear_for_tests(&key);

        let now = crate::clock::now_secs();
        let active = SessionManager::activate_local_for_tests(
            &linked,
            "devnet",
            party.as_str(),
            now,
        )
        .unwrap();

        let lock = store.lock().await.unwrap();
        let head = chain.state.head().unwrap();
        let req = JwtRequest {
            sub: party.as_str(),
            role: "agent",
            ttl_secs: 600,
            node_name: None,
            venue_branch: None,
        };

        let before = signing_audit_snapshot();
        let token = linked
            .sign_control_jwt_for_head(&req, &store, &lock, &head)
            .unwrap();
        let after = signing_audit_snapshot();

        assert!(
            after.session.jwt > before.session.jwt,
            "control head JWT must record a session-tier JWT signature"
        );

        let parts: Vec<&str> = token.split('.').collect();
        assert_eq!(parts.len(), 3);
        let header: serde_json::Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[0]).unwrap()).unwrap();
        assert_eq!(header["alg"].as_str(), Some("ML-DSA-65"));
        assert_eq!(header["sid"].as_str(), Some(active.session_id()));
        assert!(header.get("jwk").is_none());

        // Verify cryptographically against the ephemeral ML-DSA-65 session public key
        // (proving the root Ed25519 party key was not used).
        use fips204::traits::{SerDes as _, Verifier as _};
        let spki = active.verified_cert().session_public_key().as_bytes();
        let pk_bytes: [u8; fips204::ml_dsa_65::PK_LEN] = spki
            [spki.len() - fips204::ml_dsa_65::PK_LEN..]
            .try_into()
            .unwrap();
        let pk = fips204::ml_dsa_65::PublicKey::try_from_bytes(pk_bytes).unwrap();
        let sig_bytes: [u8; fips204::ml_dsa_65::SIG_LEN] = URL_SAFE_NO_PAD
            .decode(parts[2])
            .unwrap()
            .try_into()
            .unwrap();
        let signing_input = format!("{}.{}", parts[0], parts[1]);
        assert!(
            pk.verify(signing_input.as_bytes(), &sig_bytes, &[]),
            "ML-DSA-65 session public key must verify control head JWT"
        );

        let claims = claims_of(&token);
        assert_eq!(claims["sub"].as_str(), Some(party.as_str()));
        assert_eq!(claims["ctl_seq"].as_u64(), Some(head.seq));
        assert_eq!(
            claims["ctl_head"].as_str(),
            Some(head.hash.to_string().as_str())
        );
        assert_eq!(
            claims["aud"].as_str(),
            Some("silvana.agent.control.devnet")
        );

        // Wrong subject is still refused under an active session.
        let other = JwtRequest {
            sub: "someone::1220ab",
            ..req
        };
        let err = linked
            .sign_control_jwt_for_head(&other, &store, &lock, &head)
            .unwrap_err();
        assert!(err.to_string().contains("own party"), "{err}");

        SessionManager::clear_for_tests(&key);
    }

    #[tokio::test]
    async fn reload_moves_forward_only() {
        let seed = test_keys::seed32("agent_logic.signer.tests.reload");
        let (signer, store, mut chain) = linked_signer(seed, 1, "reload").await;
        let guard = Arc::clone(signer.guard());
        let first = guard.head().unwrap();
        let old_log = std::fs::read(store.dir().join(LOG_FILE)).unwrap();
        let old_head = std::fs::read(store.dir().join(HEAD_FILE)).unwrap();
        assert_eq!(guard.reload().await.unwrap(), Reload::Unchanged);

        // Another process (the CLI) appends: the running guard follows.
        let add = chain.add_pending(0x71).unwrap();
        let signed = chain.push(&add).unwrap();
        {
            let lock = store.lock().await.unwrap();
            store.append(&lock, &[signed], &[]).unwrap();
        }
        let second = chain.state.head().unwrap();
        assert_eq!(guard.reload().await.unwrap(), Reload::Advanced { from: Some(first), to: second });
        assert_eq!(guard.head(), Some(second));
        let party = chain.state.agent_party().clone();
        let req = JwtRequest { sub: party.as_str(), role: "agent", ttl_secs: 60, node_name: None, venue_branch: None };
        assert_eq!(claims_of(&signer.sign_jwt(&req).unwrap())["ctl_seq"].as_u64(), Some(2));

        // A store rolled back on disk never moves the guard back.
        std::fs::write(store.dir().join(LOG_FILE), &old_log).unwrap();
        std::fs::write(store.dir().join(HEAD_FILE), &old_head).unwrap();
        let err = guard.reload().await.unwrap_err();
        assert!(err.to_string().contains("behind the one in force"), "{err}");
        assert_eq!(guard.head(), Some(second));

        // A deleted store leaves the guard linked and strict.
        std::fs::remove_dir_all(store.dir()).unwrap();
        let err = guard.reload().await.unwrap_err();
        assert!(err.to_string().contains("stays linked"), "{err}");
        assert!(guard.is_linked() && guard.strict());

        // An unlinked guard links from a store and then follows it.
        let seed = test_keys::seed32("agent_logic.signer.tests.reload_relink");
        let (_, store, _) = stored_chain(seed, 2, "relink").await;
        let unlinked = ControlGuard::unlinked(public(seed));
        assert_eq!(unlinked.reload().await.unwrap(), Reload::Unchanged);
        let reloaded = unlinked.reload_from(&store, None).await.unwrap();
        assert!(matches!(reloaded, Reload::Advanced { from: None, .. }), "{reloaded:?}");
        assert!(unlinked.is_linked());
        let elsewhere = ControlStore::open(&temp_base("elsewhere"), Network::Devnet, store.party());
        assert!(unlinked.reload_from(&elsewhere, None).await.is_err());
    }

    #[tokio::test]
    async fn discovery_moves_an_earlier_versions_store_into_the_agent_folder() {
        let seed = test_keys::seed32("agent_logic.signer.tests.discovery_legacy");
        let party = party_for(seed, "agent-1").unwrap();
        let root = temp_base("legacy");
        let legacy = root.join("home/.silvana-agent/devnet").join(party.as_str().replace("::", "__"));
        let old = ControlStore::open(&legacy, Network::Devnet, &party);
        let chain = TestChain::build(seed, &party, Network::Devnet, 1).unwrap();
        let lock = old.lock().await.unwrap();
        old.append(&lock, &chain.entries, &[]).unwrap();
        drop(lock);
        let marker = crate::control_store::ControlMarker {
            network: Network::Devnet,
            head: HeadRef { seq: 1, hash: *chain.entries[0].hash() },
        };
        let env = ControlEnv {
            home: Some(root.join("home").into_os_string()),
            chain: Some("devnet".into()),
            marker: Some(marker.to_string()),
            party: Some(party.to_string()),
            agent_dir: Some(root.join("agent")),
            ..ControlEnv::default()
        };
        // The sign command checks the old location too, before anything moved.
        let unlinked = signer_with(seed, ControlGuard::unlinked(public(seed)));
        let err = unlinked.sign_raw_cli_with(b"hello", &env).unwrap_err().to_string();
        assert!(err.contains(&*old.dir().to_string_lossy()), "{err}");
        assert!(!root.join("agent/control").exists());
        assert!(resolve_with(&Secret::seal(&mut { seed }).unwrap(), &env).unwrap().guard().is_linked());
        assert!(root.join("agent/control").join(crate::control_store::LOG_FILE).exists());
        assert!(old.dir().join(crate::control_store::LOG_FILE).exists(), "the old store stays");
        let err = unlinked.sign_raw_cli_with(b"hello", &env).unwrap_err().to_string();
        assert!(err.contains("refused for a linked agent"), "{err}");
    }

    #[tokio::test]
    async fn discovery_follows_the_linked_marker() {
        let env_for = |base: &std::path::Path, store: &ControlStore, marker: Option<String>| ControlEnv {
            control_dir: Some(base.as_os_str().to_owned()),
            home: None,
            chain: Some("devnet".into()),
            marker,
            party: Some(store.party().to_string()),
            agent_dir: None,
        };
        let marker_of = |chain: &TestChain| ControlMarker { network: Network::Devnet, head: chain.state.head().unwrap() }.to_string();
        let key_of = |seed: [u8; 32]| Secret::seal(&mut { seed }).unwrap();

        // At the marker: linked.
        let seed = test_keys::seed32("agent_logic.signer.tests.discovery_at_marker");
        let (base, store, chain) = stored_chain(seed, 2, "at-marker").await;
        let env = env_for(&base, &store, Some(marker_of(&chain)));
        let signer = resolve_with(&key_of(seed), &env).unwrap();
        assert!(signer.guard().is_linked());
        assert_eq!(signer.guard().head(), chain.state.head());

        // The control dir deleted: refused.
        let seed = test_keys::seed32("agent_logic.signer.tests.discovery_deleted");
        let (base, store, chain) = stored_chain(seed, 1, "deleted").await;
        let env = env_for(&base, &store, Some(marker_of(&chain)));
        std::fs::remove_dir_all(store.dir()).unwrap();
        let err = format!("{:#}", resolve_with(&key_of(seed), &env).unwrap_err());
        assert!(err.contains("store") && err.contains("missing"), "{err}");
        // Also when PARTY_AGENT is unset and the store is looked up by key.
        let env = ControlEnv { party: None, ..env };
        assert!(resolve_with(&key_of(seed), &env).is_err());
        assert!(installed(&public(seed)).is_none(), "a refusal installs nothing");

        // The store behind the marker, or diverging from it: refused.
        let seed = test_keys::seed32("agent_logic.signer.tests.discovery_behind");
        let (base, store, mut chain) = stored_chain(seed, 1, "behind").await;
        let add = chain.add_pending(0x72).unwrap();
        chain.push(&add).unwrap();
        let env = env_for(&base, &store, Some(marker_of(&chain)));
        let err = format!("{:#}", resolve_with(&key_of(seed), &env).unwrap_err());
        assert!(err.contains("behind the linked marker"), "{err}");
        let forged = format!("devnet:1:{}", agent_control::Hash32([0x11; 32]));
        let env = env_for(&base, &store, Some(forged));
        let err = format!("{:#}", resolve_with(&key_of(seed), &env).unwrap_err());
        assert!(err.contains("diverges"), "{err}");

        // Unmapped or unset networks: refused while the marker is set.
        let env = env_for(&base, &store, Some(format!("devnet:1:{}", chain.entries[0].hash())));
        for chain_name in [None, Some("testnet".to_string()), Some("mainnet".to_string())] {
            let env = ControlEnv { chain: chain_name.clone(), ..env.clone() };
            assert!(resolve_with(&key_of(seed), &env).is_err(), "{chain_name:?}");
        }
        // A malformed marker is refused too.
        let env = ControlEnv { marker: Some("devnet:x".into()), ..env.clone() };
        assert!(resolve_with(&key_of(seed), &env).is_err());

        // No marker and no store: unlinked, as today.
        let seed = test_keys::seed32("agent_logic.signer.tests.discovery_none");
        let base = temp_base("none");
        let env = ControlEnv { control_dir: Some(base.into_os_string()), chain: Some("devnet".into()), ..ControlEnv::default() };
        assert!(!resolve_with(&key_of(seed), &env).unwrap().guard().is_linked());

        // No marker but a stored log: linked.
        let seed = test_keys::seed32("agent_logic.signer.tests.discovery_no_marker");
        let (base, store, _) = stored_chain(seed, 1, "no-marker").await;
        let env = env_for(&base, &store, None);
        assert!(resolve_with(&key_of(seed), &env).unwrap().guard().is_linked());

        // The marker of another PARTY_AGENT key does not cover this one.
        let seed = test_keys::seed32("agent_logic.signer.tests.discovery_other_key");
        let (base, store, _) = stored_chain(test_keys::seed32("agent_logic.signer.tests.discovery_other_store"), 1, "other-key").await;
        let env = ControlEnv { marker: Some(format!("devnet:1:{}", agent_control::Hash32([1; 32]))), ..env_for(&base, &store, None) };
        assert!(!resolve_with(&key_of(seed), &env).unwrap().guard().is_linked());
    }

    #[tokio::test]
    async fn control_entries_are_signed_in_full_and_only_after_the_head() {
        let seed = test_keys::seed32("agent_logic.signer.tests.entries");
        let party = party_for(seed, "agent-1").unwrap();
        let mut chain = TestChain::new(seed, &party, Network::Devnet).unwrap();
        let unlinked = signer_with(seed, ControlGuard::unlinked(public(seed)));
        let link = chain.link_pending(0x21).unwrap();
        let signed = unlinked.sign_control_entry(&link).unwrap();
        assert_eq!(signed, chain.push(&link).unwrap(), "PureEdDSA over the full entry");
        let add = chain.add_pending(0x73).unwrap();
        let err = unlinked.sign_control_entry(&add).unwrap_err();
        assert!(err.to_string().contains("only the first control entry"), "{err}");
        // Another key's entry is refused.
        let stranger_seed = test_keys::seed32("agent_logic.signer.tests.entries_stranger");
        let stranger = signer_with(stranger_seed, ControlGuard::unlinked(public(stranger_seed)));
        assert!(stranger.sign_control_entry(&link).is_err());

        let (linked, _, mut chain) = linked_signer(test_keys::seed32("agent_logic.signer.tests.entries_linked"), 1, "entries").await;
        let next = chain.add_pending(0x74).unwrap();
        assert!(linked.sign_control_entry(&next).is_ok());
        chain.push(&next).unwrap();
        let ahead = chain.add_pending(0x75).unwrap();
        let err = linked.sign_control_entry(&ahead).unwrap_err();
        assert!(err.to_string().contains("does not follow the head"), "{err}");
    }

    #[tokio::test]
    async fn p384_signer_signs_jwt_requests_tx_multihash_and_orders() {
        use p384::ecdsa::signature::Verifier as P384Verifier;

        let (priv_b64, pub_b58) = crate::sign::generate_p384_keypair().unwrap();
        let signer = AgentSigner::from_private_key(&priv_b64).unwrap();
        assert_eq!(signer.key_spec(), PartyKeySpec::EcP384);
        assert_eq!(signer.signing_scheme(), message_signing::SIGNING_SCHEME_ECDSA_P384);
        assert_eq!(bs58::encode(signer.public_key().as_bytes()).into_string(), pub_b58);
        let party = format!("p384-agent::{}", crate::config::key_namespace(signer.public_key().as_bytes()));
        assert_eq!(crate::config::party_matches_public_key(&party, signer.public_key().as_bytes()), Some(true));

        // 1. ES384 embedded-JWK JWT with 96-byte R||S signature.
        let jwt = signer
            .sign_jwt(&JwtRequest {
                sub: &party,
                role: "agent",
                ttl_secs: 60,
                node_name: Some("node-1"),
                venue_branch: None,
            })
            .unwrap();
        let parts: Vec<&str> = jwt.split('.').collect();
        assert_eq!(parts.len(), 3);
        let header: serde_json::Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[0]).unwrap()).unwrap();
        assert_eq!(header["alg"], "ES384");
        assert_eq!(header["jwk"]["kty"], "EC");
        assert_eq!(header["jwk"]["crv"], "P-384");
        let sig_raw = URL_SAFE_NO_PAD.decode(parts[2]).unwrap();
        assert_eq!(
            sig_raw.len(),
            96,
            "RFC 7518 ES384 signature is 96-byte R||S"
        );
        let p384_sig = p384::ecdsa::Signature::from_slice(&sig_raw).unwrap();
        use p384::pkcs8::DecodePublicKey;
        let vk = p384::ecdsa::VerifyingKey::from_public_key_der(signer.public_key().as_bytes())
            .unwrap();
        let signing_input = format!("{}.{}", parts[0], parts[1]);
        vk.verify(signing_input.as_bytes(), &p384_sig).unwrap();

        // 2. Request signature (ecdsa-p384-sha256-v1) verifies via message-signing.
        let canonical = message_signing::canonical_register_agent(&pub_b58, Some("AGT-TEST"));
        let msg_sig = signer.sign_request(&canonical).unwrap();
        assert_eq!(msg_sig.signing_scheme, message_signing::SIGNING_SCHEME_ECDSA_P384);
        message_signing::verify_canonical_key(
            &signer.party_public_key(),
            &canonical,
            &msg_sig.signature_b64,
            &msg_sig.signing_scheme,
        )
        .unwrap();

        // 3. Transaction hash + onboarding multihash DER signatures verify via message-signing.
        let auth = unrestricted(&signer).await;
        let tx_hash = [0x42u8; 32];
        let tx_sig = signer
            .sign_transaction(&auth, &TxHash::for_tests(tx_hash).unwrap())
            .unwrap();
        message_signing::verify_canton_hash_signature(
            &signer.party_public_key(),
            &tx_hash,
            &tx_sig,
        )
        .unwrap();
        let mh = multihash(0x12);
        let mh_sig = signer.sign_onboarding_multihash(&mh).unwrap();
        message_signing::verify_canton_hash_signature(
            &signer.party_public_key(),
            &mh,
            &mh_sig,
        )
        .unwrap();

        // 4. Order signature verifies via AgentKey.
        let signed_order = signer
            .sign_order(&OrderToSign {
                market_id: "CC-USDC",
                order_type: "bid",
                price: "1.0",
                quantity: "2.0",
                nonce: 42,
            })
            .unwrap();
        assert!(crate::auth::verify_order_signature_with_agent_key(
            &signer.public_key(),
            &signed_order.signed_data,
            &signed_order.signature,
        ));
    }

    #[tokio::test]
    async fn remote_p384_signer_seam_verifies_jwt_request_canton_and_order_signatures() {
        use p384::ecdsa::signature::Signer as _;
        use p384::pkcs8::{DecodePublicKey as _, EncodePublicKey};

        struct MockKmsP384 {
            sk: p384::ecdsa::SigningKey,
            spki: [u8; message_signing::P384_SPKI_LEN],
            delay: std::time::Duration,
            timeout: std::time::Duration,
        }

        #[async_trait::async_trait]
        impl RemoteP384Signer for MockKmsP384 {
            fn spki_der(&self) -> [u8; message_signing::P384_SPKI_LEN] {
                self.spki
            }
            fn sign_timeout(&self) -> std::time::Duration {
                self.timeout
            }
            async fn sign_der(&self, message: &[u8]) -> Result<Vec<u8>> {
                if !self.delay.is_zero() {
                    tokio::time::sleep(self.delay).await;
                }
                let sig: p384::ecdsa::Signature = self.sk.sign(message);
                Ok(sig.to_der().as_bytes().to_vec())
            }
        }

        let sk = test_keys::p384::signing_key("agent_logic.signer.tests.remote_p384");
        let spki: [u8; message_signing::P384_SPKI_LEN] = sk
            .verifying_key()
            .to_public_key_der()
            .unwrap()
            .as_bytes()
            .try_into()
            .unwrap();
        let kms = Arc::new(MockKmsP384 {
            sk: sk.clone(),
            spki,
            delay: std::time::Duration::ZERO,
            timeout: remote::DEFAULT_REMOTE_SIGN_TIMEOUT,
        });
        let signer = resolve_remote_p384_with(kms, &ControlEnv::default()).unwrap();
        assert_eq!(signer.key_spec(), PartyKeySpec::EcP384);
        assert_eq!(signer.public_key(), AgentKey::EcP384(spki));

        // 1. ES384 JWT (DER -> fixed 96-byte R || S) verifies.
        let party_id = format!("kms::{}", signer.party_public_key().canton_fingerprint());
        let token = signer
            .sign_jwt(&JwtRequest {
                sub: &party_id,
                role: "trader",
                node_name: None,
                ttl_secs: 300,
                venue_branch: None,
            })
            .unwrap();
        let parts: Vec<&str> = token.split('.').collect();
        assert_eq!(parts.len(), 3);
        let sig_bytes = URL_SAFE_NO_PAD.decode(parts[2]).unwrap();
        assert_eq!(sig_bytes.len(), 96);
        let parsed = p384::ecdsa::Signature::from_slice(&sig_bytes).unwrap();
        let msg = format!("{}.{}", parts[0], parts[1]);
        use p384::ecdsa::signature::Verifier as _;
        p384::ecdsa::VerifyingKey::from(
            p384::PublicKey::from_public_key_der(&spki).unwrap(),
        )
        .verify(msg.as_bytes(), &parsed)
        .unwrap();

        // 2. Request MessageSignature verifies.
        let canonical = message_signing::canonical_register_agent(
            &signer.party_public_key().to_base58(),
            Some("AGT-KMSTEST"),
        );
        let msg_sig = signer.sign_request(&canonical).unwrap();
        message_signing::verify_canonical_key(
            &signer.party_public_key(),
            &canonical,
            &msg_sig.signature_b64,
            &msg_sig.signing_scheme,
        )
        .unwrap();

        // 3. Transaction hash + onboarding multihash DER signatures verify.
        let auth = unrestricted(&signer).await;
        let tx_hash = [0x77u8; 32];
        let tx_sig = signer
            .sign_transaction(&auth, &TxHash::for_tests(tx_hash).unwrap())
            .unwrap();
        message_signing::verify_canton_hash_signature(&signer.party_public_key(), &tx_hash, &tx_sig)
            .unwrap();
        let mh = multihash(0x12);
        let mh_sig = signer.sign_onboarding_multihash(&mh).unwrap();
        message_signing::verify_canton_hash_signature(&signer.party_public_key(), &mh, &mh_sig)
            .unwrap();

        // 4. Order signature verifies.
        let signed_order = signer
            .sign_order(&OrderToSign {
                market_id: "CC-USDC",
                order_type: "offer",
                price: "1.5",
                quantity: "3.0",
                nonce: 9,
            })
            .unwrap();
        assert!(crate::auth::verify_order_signature_with_agent_key(
            &signer.public_key(),
            &signed_order.signed_data,
            &signed_order.signature,
        ));

        // 5. A misconfigured remote KMS key signing with a different scalar than spki_der is rejected.
        let wrong_sk = test_keys::p384::signing_key("agent_logic.signer.tests.remote_p384_wrong");
        let mismatched = Arc::new(MockKmsP384 {
            sk: wrong_sk,
            spki,
            delay: std::time::Duration::ZERO,
            timeout: remote::DEFAULT_REMOTE_SIGN_TIMEOUT,
        });
        let bad_signer = resolve_remote_p384_with(mismatched, &ControlEnv::default()).unwrap();
        let err = bad_signer.sign_onboarding_multihash(&mh).unwrap_err();
        assert!(
            err.to_string()
                .contains("failed verification against SPKI"),
            "{err}"
        );

        // 6. A hanging remote KMS signer is cut off at its bounded timeout.
        let slow = Arc::new(MockKmsP384 {
            sk,
            spki,
            delay: std::time::Duration::from_secs(5),
            timeout: std::time::Duration::from_millis(60),
        });
        let slow_signer = resolve_remote_p384_with(slow, &ControlEnv::default()).unwrap();
        let started = std::time::Instant::now();
        let timeout_err = slow_signer
            .sign_request(&canonical)
            .err()
            .expect("hanging remote signer must time out");
        assert!(timeout_err.to_string().contains("timed out"), "{timeout_err}");
        assert!(started.elapsed() < std::time::Duration::from_millis(500));
    }

    #[tokio::test]
    async fn remote_p384_signer_builds_signs_and_drops_inside_tokio_runtime() {
        use p384::pkcs8::EncodePublicKey;

        struct RuntimeMockKms {
            sk: p384::ecdsa::SigningKey,
            spki: [u8; message_signing::P384_SPKI_LEN],
        }

        #[async_trait::async_trait]
        impl RemoteP384Signer for RuntimeMockKms {
            fn spki_der(&self) -> [u8; message_signing::P384_SPKI_LEN] {
                self.spki
            }
            async fn sign_der(&self, message: &[u8]) -> Result<Vec<u8>> {
                use p384::ecdsa::signature::Signer as _;
                let sig: p384::ecdsa::Signature = self.sk.sign(message);
                Ok(sig.to_der().as_bytes().to_vec())
            }
        }

        let sk = test_keys::p384::signing_key("agent_logic.signer.tests.remote_p384_runtime");
        let spki: [u8; message_signing::P384_SPKI_LEN] = sk
            .verifying_key()
            .to_public_key_der()
            .unwrap()
            .as_bytes()
            .try_into()
            .unwrap();
        let kms = Arc::new(RuntimeMockKms { sk, spki });
        let signer = resolve_remote_p384_with(kms, &ControlEnv::default()).unwrap();
        let mh = multihash(0x33);
        let sig = signer.sign_onboarding_multihash(&mh).unwrap();
        message_signing::verify_canton_hash_signature(&signer.party_public_key(), &mh, &sig)
            .unwrap();
        drop(signer);
    }

    #[test]
    fn remote_p384_signer_rejects_ninth_concurrent_call_immediately() {
        use p384::ecdsa::signature::Signer as _;
        use p384::pkcs8::EncodePublicKey;
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct GatedKms {
            spki: [u8; message_signing::P384_SPKI_LEN],
            precomputed_sig: Vec<u8>,
            entered: Arc<AtomicUsize>,
            release: tokio::sync::watch::Receiver<bool>,
        }

        #[async_trait::async_trait]
        impl RemoteP384Signer for GatedKms {
            fn spki_der(&self) -> [u8; message_signing::P384_SPKI_LEN] {
                self.spki
            }
            fn sign_timeout(&self) -> std::time::Duration {
                std::time::Duration::from_secs(5)
            }
            async fn sign_der(&self, _message: &[u8]) -> Result<Vec<u8>> {
                self.entered.fetch_add(1, Ordering::AcqRel);
                let mut rx = self.release.clone();
                while !*rx.borrow_and_update() {
                    if rx.changed().await.is_err() {
                        break;
                    }
                }
                Ok(self.precomputed_sig.clone())
            }
        }

        let sk = test_keys::p384::signing_key("agent_logic.signer.tests.remote_p384_queue");
        let spki: [u8; message_signing::P384_SPKI_LEN] = sk
            .verifying_key()
            .to_public_key_der()
            .unwrap()
            .as_bytes()
            .try_into()
            .unwrap();
        let mh = multihash(0x44);
        let precomputed_sig: p384::ecdsa::Signature = sk.sign(&mh);
        let entered = Arc::new(AtomicUsize::new(0));
        let (release_tx, release_rx) = tokio::sync::watch::channel(false);
        let kms = Arc::new(GatedKms {
            spki,
            precomputed_sig: precomputed_sig.to_der().as_bytes().to_vec(),
            entered: Arc::clone(&entered),
            release: release_rx,
        });
        let signer = resolve_remote_p384_with(kms, &ControlEnv::default()).unwrap();

        let mut threads = Vec::new();
        for _ in 0..MAX_CONCURRENT_REMOTE_SIGNS {
            let s = signer.clone();
            threads.push(
                std::thread::Builder::new()
                    .spawn(move || s.sign_onboarding_multihash(&mh))
                    .unwrap(),
            );
        }

        let wait_start = std::time::Instant::now();
        while entered.load(Ordering::Acquire) < MAX_CONCURRENT_REMOTE_SIGNS {
            assert!(
                wait_start.elapsed() < std::time::Duration::from_secs(5),
                "timed out waiting for 8 concurrent remote signs"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        let started = std::time::Instant::now();
        let err = signer.sign_onboarding_multihash(&mh).unwrap_err();
        assert!(err.to_string().contains("queue is full"), "{err}");
        assert!(started.elapsed() < std::time::Duration::from_millis(50));

        let _ = release_tx.send(true);
        for t in threads {
            t.join().unwrap().unwrap();
        }
    }

    #[test]
    fn raw_cli_refuses_agent_session_documents() {
        let mut seed = test_keys::seed32("agent_logic.signer.tests.raw_cli_session_documents");
        let key = SealedPartyKey::seal_ed25519(&mut seed).unwrap();
        let signer = resolve_with(&key, &ControlEnv::default()).unwrap();
        let err = signer
            .sign_raw_cli_with(b"scheme=silvana.agent-session.v1\nnetwork=devnet", &ControlEnv::default())
            .unwrap_err();
        assert!(err.to_string().contains("session document"), "{err}");
    }

    #[tokio::test]
    async fn session_delegates_jwt_request_and_order_while_fee_consent_and_tx_stay_on_party_key() {
        let mut seed = test_keys::seed32("agent_logic.signer.tests.session_delegates");
        let key = SealedPartyKey::seal_ed25519(&mut seed).unwrap();
        let signer = resolve_with(&key, &ControlEnv::default()).unwrap();
        let party_id = format!("lp-sess::{}", signer.party_public_key().canton_fingerprint());

        let now = jwt::now_secs().unwrap();
        let before = signing_audit_snapshot();
        let active = SessionManager::activate_local_for_tests(&signer, "devnet", &party_id, now).unwrap();
        let after_open = signing_audit_snapshot().delta_since(before);
        assert!(after_open.party.session_cert >= 1);

        // 1. Multiple JWT mints reuse TokenCache and use 0 party-key signatures.
        let req = JwtRequest {
            sub: &party_id,
            role: "trader",
            ttl_secs: 900,
            node_name: Some("node-1"),
            venue_branch: None,
        };
        let before_ops = signing_audit_snapshot();
        let t1 = signer.sign_jwt(&req).unwrap();
        let t2 = signer.sign_jwt(&req).unwrap();
        assert_eq!(t1, t2, "TokenCache must deduplicate fresh session JWTs");
        let header_json = URL_SAFE_NO_PAD.decode(t1.split('.').next().unwrap()).unwrap();
        let header: serde_json::Value = serde_json::from_slice(&header_json).unwrap();
        assert_eq!(header["alg"], "ML-DSA-65");
        assert_eq!(header["sid"], active.session_id());
        assert!(header.get("jwk").is_none());

        // 2. Operational request_signature uses ML-DSA-65 session key (0 party-key sigs).
        let prep_canon = message_signing::canonical_execute_request("tx-sess-1", "c2ln");
        let req_sig = signer.sign_request(&prep_canon).unwrap();
        assert_eq!(req_sig.signing_scheme, message_signing::SIGNING_SCHEME_ML_DSA_65);
        message_signing::verify_canonical_key(
            active.verified_cert().session_public_key(),
            &prep_canon,
            &req_sig.signature_b64,
            &req_sig.signing_scheme,
        )
        .unwrap();

        // 3. CLOB order uses canonical_order_v2 + ML-DSA-65 session key (0 party-key sigs).
        let signed_order = signer
            .sign_order(&OrderToSign {
                market_id: "CC-USDC",
                order_type: "bid",
                price: "0.25",
                quantity: "100",
                nonce: 42,
            })
            .unwrap();
        assert_eq!(
            message_signing::agent_session::extract_order_session_id(&signed_order.signed_data)
                .as_deref(),
            Some(active.session_id())
        );
        assert!(signer.verify_order_signature(&signed_order.signed_data, &signed_order.signature));
        message_signing::agent_session::verify_order_with_session(
            active.verified_cert(),
            "CC-USDC",
            42,
            "bid",
            "0.25",
            "100",
            &signed_order.signed_data,
            &signed_order.signature,
        )
        .unwrap();

        let delta_ops = signing_audit_snapshot().delta_since(before_ops);
        assert!(delta_ops.session.jwt >= 1);
        assert!(delta_ops.session.request >= 1);
        assert!(delta_ops.session.order >= 1);

        // Verify fail-closed: clearing active session while ever_activated refuses legacy party fallback
        // (and while active, none of the three ops above used the party key).
        let (token_parts_count, sig_len) = (
            t1.split('.').count(),
            URL_SAFE_NO_PAD.decode(t1.split('.').nth(2).unwrap()).unwrap().len(),
        );
        assert_eq!(token_parts_count, 3);
        assert_eq!(sig_len, message_signing::ML_DSA_65_SIGNATURE_LEN);
        assert_eq!(req_sig.signing_scheme, message_signing::SIGNING_SCHEME_ML_DSA_65);
        assert_eq!(
            STANDARD.decode(&signed_order.signature).unwrap().len(),
            message_signing::ML_DSA_65_SIGNATURE_LEN
        );

        // 4. Q1: FeeConsent and Transaction ALWAYS use the root party key directly.
        let before_q1 = signing_audit_snapshot();
        let auth = signer
            .authorize(&[Spend::FeeConsent {
                key: "tx-q1",
                fees_json: "[{\"amount_cc\":\"0.1\"}]",
            }])
            .await
            .unwrap();
        let fee_sig = signer
            .sign_fee_consent(
                &auth,
                &FeeConsent::Transaction {
                    party_id: &party_id,
                    transaction_id: "tx-q1",
                    fees_json: "[{\"amount_cc\":\"0.1\"}]",
                },
            )
            .unwrap();
        assert_eq!(fee_sig.signing_scheme, message_signing::SIGNING_SCHEME);
        let tx_hash = TxHash::for_tests([0x77u8; 32]).unwrap();
        let _tx_sig = signer.sign_transaction(&auth, &tx_hash).unwrap();
        let delta_q1 = signing_audit_snapshot().delta_since(before_q1);
        assert!(delta_q1.party.fee_consent >= 1);
        assert!(delta_q1.party.transaction >= 1);

        SessionManager::clear_for_tests(&signer.public_key());
    }

    #[test]
    fn request_kind_recognizes_all_agent_sent_canonical_builders() {
        let cases: Vec<(Vec<u8>, RequestKind, bool)> = vec![
            (
                message_signing::canonical_prepare_request(1, "params"),
                RequestKind::PrepareTransaction,
                false,
            ),
            (
                message_signing::canonical_prepare_atomic_request("atomic"),
                RequestKind::PrepareAtomicTransaction,
                false,
            ),
            (
                message_signing::canonical_execute_request("tx-1", "c2ln"),
                RequestKind::ExecuteTransaction,
                false,
            ),
            (
                message_signing::canonical_execute_request_v2(
                    "tx-v2",
                    &[("1220fp1".to_string(), "sig1".to_string())],
                ),
                RequestKind::ExecuteTransactionV2,
                false,
            ),
            (
                message_signing::canonical_prepare_pay_fee_request("prop-1", "taker"),
                RequestKind::PreparePayFee,
                false,
            ),
            (
                message_signing::canonical_execute_pay_fee_request(
                    "prop-1",
                    "taker",
                    "tx-fee",
                    "c2ln",
                ),
                RequestKind::ExecutePayFee,
                false,
            ),
            (
                message_signing::canonical_register_agent("pk", Some("AGT-123")),
                RequestKind::RegisterAgent,
                true,
            ),
            (
                message_signing::canonical_get_onboarding_status("pk"),
                RequestKind::GetOnboardingStatus,
                true,
            ),
            (
                message_signing::canonical_submit_onboarding_signature("party::1220", "sig"),
                RequestKind::SubmitOnboardingSignature,
                true,
            ),
            (
                message_signing::canonical_register_composite_agent(
                    "comp",
                    Some("AGT-123"),
                    None,
                    Some("comp"),
                    &["1220r1".to_string(), "1220r2".to_string()],
                    2,
                    &["1220o1".to_string(), "1220o2".to_string()],
                    2,
                    &[],
                    1,
                ),
                RequestKind::RegisterCompositeAgent,
                true,
            ),
            (
                message_signing::canonical_submit_composite_onboarding(1, "comp::1220", 4),
                RequestKind::SubmitCompositeOnboardingSignatures,
                true,
            ),
            (
                message_signing::canonical_get_party_topology_state("comp::1220"),
                RequestKind::GetPartyTopologyState,
                false,
            ),
            (
                message_signing::canonical_prepare_key_rotation(
                    "comp::1220",
                    "operational",
                    &["1220o3".to_string()],
                    2,
                ),
                RequestKind::PrepareKeyRotation,
                false,
            ),
            (
                message_signing::canonical_execute_key_rotation(
                    "comp::1220",
                    "operational",
                    2,
                    &["1220o3".to_string()],
                    2,
                ),
                RequestKind::ExecuteKeyRotation,
                false,
            ),
            (
                message_signing::canonical_prepare_hosting_update(
                    "comp::1220",
                    "add",
                    Some("PAR::other::1220"),
                    Some("confirmation"),
                    1,
                    false,
                ),
                RequestKind::PrepareHostingUpdate,
                false,
            ),
            (
                message_signing::canonical_submit_hosting_proposal("comp::1220", true, 2, "aa"),
                RequestKind::SubmitHostingProposal,
                false,
            ),
            (
                message_signing::canonical_export_hosting_acs("comp::1220", "PAR::other::1220", 0),
                RequestKind::ExportHostingAcs,
                false,
            ),
        ];

        assert_eq!(cases.len(), RequestKind::ALL.len());
        for (canonical, expected_kind, expected_onboarding) in cases {
            let parsed = RequestKind::of(&canonical);
            assert_eq!(parsed, Some(expected_kind));
            assert_eq!(expected_kind.is_onboarding(), expected_onboarding);
        }
    }

    #[test]
    fn composite_signer_signs_execute_request_v2_direct_and_with_session() {
        use crate::config::{decode_party_private_key, derive_party_public_key};
        use crate::secret::CompositeSealedKey;
        use message_signing::PartyKeySpec;
        use message_signing::agent_session::OperationalKeyCert;

        let (root_p384_priv, _) =
            crate::sign::generate_keypair_for_spec(PartyKeySpec::EcP384).unwrap();
        let (root_mldsa_priv, _) =
            crate::sign::generate_keypair_for_spec(PartyKeySpec::MlDsa65).unwrap();
        let (op_p384_priv, _) =
            crate::sign::generate_keypair_for_spec(PartyKeySpec::EcP384).unwrap();
        let (op_mldsa_priv, _) =
            crate::sign::generate_keypair_for_spec(PartyKeySpec::MlDsa65).unwrap();

        let root_p384_sealed = match decode_party_private_key(root_p384_priv.as_str()).unwrap() {
            SealedPartyKey::EcP384(s) => s,
            _ => panic!("expected P-384 root key"),
        };
        let root_mldsa_sealed = decode_party_private_key(root_mldsa_priv.as_str()).unwrap();
        let op_p384_sealed = match decode_party_private_key(op_p384_priv.as_str()).unwrap() {
            SealedPartyKey::EcP384(s) => s,
            _ => panic!("expected P-384 op key"),
        };
        let op_mldsa_sealed = decode_party_private_key(op_mldsa_priv.as_str()).unwrap();

        let root_p384_pk =
            derive_party_public_key(&SealedPartyKey::EcP384(root_p384_sealed.clone())).unwrap();
        let root_mldsa_pk = derive_party_public_key(&root_mldsa_sealed).unwrap();
        let op_p384_pk =
            derive_party_public_key(&SealedPartyKey::EcP384(op_p384_sealed.clone())).unwrap();
        let op_mldsa_pk = derive_party_public_key(&op_mldsa_sealed).unwrap();

        let message_signing::PartyPublicKey::EcP384(root_p384_spki) = root_p384_pk.clone() else {
            panic!("expected P-384 root spki");
        };
        let message_signing::PartyPublicKey::MlDsa65(root_mldsa_spki) = root_mldsa_pk.clone()
        else {
            panic!("expected ML-DSA-65 root spki");
        };

        let composite_key = SealedPartyKey::from_composite(CompositeSealedKey {
            op_p384: op_p384_sealed,
            op_mldsa65: Box::new(op_mldsa_sealed),
            root_p384_spki,
            root_mldsa65_spki: root_mldsa_spki,
            root_p384: Some(root_p384_sealed),
            root_mldsa65: Some(Box::new(root_mldsa_sealed)),
        });
        let signer = resolve_with(&composite_key, &ControlEnv::default()).unwrap();
        let party_id = format!("comp-v2::{}", signer.public_key().namespace());

        let canonical = message_signing::canonical_execute_request_v2(
            "tx-comp-1",
            &[
                (op_p384_pk.canton_fingerprint(), "cDM4NA==".to_string()),
                (op_mldsa_pk.canton_fingerprint(), "bWxkc2E=".to_string()),
            ],
        );

        // 1. Direct operational composite signing (no active session)
        let direct_sig = signer.sign_request(&canonical).unwrap();
        assert_eq!(
            direct_sig.signing_scheme,
            message_signing::SIGNING_SCHEME_COMPOSITE_P384_MLDSA65
        );
        let raw_sig = STANDARD.decode(&direct_sig.signature_b64).unwrap();
        message_signing::verify_composite_p384_mldsa65_canonical(
            &op_p384_pk,
            &op_mldsa_pk,
            &canonical,
            &raw_sig,
        )
        .unwrap();

        // 2. Active 1-hour ML-DSA-65 session signing
        let now = jwt::now_secs().unwrap();
        let op_cert = OperationalKeyCert {
            network: "devnet".to_string(),
            party_id: party_id.clone(),
            dnd_serial: 1,
            ptp_serial: 1,
            root_p384_public_key: root_p384_pk,
            root_mldsa65_public_key: root_mldsa_pk,
            op_p384_public_key: op_p384_pk,
            op_mldsa65_public_key: op_mldsa_pk,
            issued_at: now,
        };
        let op_cert_canonical = op_cert.canonical_bytes().unwrap();
        let op_cert_sig = signer
            .sign_root_delegation_canonical(&op_cert_canonical)
            .unwrap();
        SessionManager::set_composite_op_cert(
            &signer.public_key(),
            session::OpCertBundle {
                op_cert_canonical_b64: STANDARD.encode(&op_cert_canonical),
                op_cert_sig_b64: STANDARD.encode(&op_cert_sig),
                root_links: Vec::new(),
            },
        );
        let active =
            SessionManager::activate_local_for_tests(&signer, "devnet", &party_id, now).unwrap();
        let sess_sig = signer.sign_request(&canonical).unwrap();
        assert_eq!(sess_sig.signing_scheme, message_signing::SIGNING_SCHEME_ML_DSA_65);
        message_signing::verify_canonical_key(
            active.verified_cert().session_public_key(),
            &canonical,
            &sess_sig.signature_b64,
            &sess_sig.signing_scheme,
        )
        .unwrap();

        SessionManager::clear_for_tests(&signer.public_key());
    }
}
