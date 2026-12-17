//! Which intents the agent key may sign.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use agent_control::{
    AgentKey, AgentSignable, AnyReceipt, ControlState, HeadClaim, HeadRef, Network, PartyId,
    SCHEME_CONTROL, SCHEME_HEAD, SCHEME_RECEIPT, SCHEME_RECEIPT_V2, SCHEME_RECEIPT_V3,
    SignablePurpose, VerifiedLog, replay,
};
use anyhow::{Result, anyhow, bail, ensure};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;

use super::authorize::{Authorization, Refusal, Spend};
use super::{FeeConsentKind, RequestKind, SigningIntent};
use crate::control_store::{ControlMarker, ControlStore, StoredLog};

/// Length of the Canton onboarding multihash.
pub const ONBOARDING_MULTIHASH_LEN: usize = 34;

/// First bytes of an order's canonical JSON (sorted keys).
const ORDER_PREFIX: &[u8] = b"{\"market_id\":";

static NEXT_GUARD_ID: AtomicU64 = AtomicU64::new(1);

/// Applies the signing rules for one agent key.
#[derive(Debug)]
pub struct ControlGuard {
    id: u64,
    public_key: AgentKey,
    mode: RwLock<Mode>,
}

#[derive(Clone, Debug)]
enum Mode {
    /// No control log: today's rules, no policy.
    Unlinked,
    /// A verified control log is in force.
    Linked(Arc<LinkedView>),
}

/// The verified control log a linked guard enforces, with its replayed state.
#[derive(Clone, Debug)]
pub struct LinkedView {
    store: ControlStore,
    log: VerifiedLog,
    state: ControlState,
}

impl LinkedView {
    pub fn store(&self) -> &ControlStore {
        &self.store
    }

    pub fn log(&self) -> &VerifiedLog {
        &self.log
    }

    pub fn state(&self) -> &ControlState {
        &self.state
    }

    /// The last accepted entry.
    pub fn head(&self) -> HeadRef {
        self.log.head()
    }
}

/// What a reload did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reload {
    Unchanged,
    Advanced { from: Option<HeadRef>, to: HeadRef },
}

/// The linked view of `stored`, checked against the key and the marker.
fn view_from(
    store: &ControlStore,
    public_key: AgentKey,
    stored: StoredLog,
    marker: Option<&ControlMarker>,
) -> Result<LinkedView> {
    if *stored.log.agent_key() != public_key {
        if stored
            .log
            .entries()
            .iter()
            .any(|e| e.entry().agent_key() == &public_key)
        {
            bail!(
                "the control log in {} rotated to a new key; restart the agent daemon to load the updated .env keys",
                store.dir().display()
            );
        }
        bail!(
            "the control log in {} belongs to another key",
            store.dir().display()
        );
    }
    let state = replay(&stored.log, &stored.documents).map_err(|e| {
        anyhow!(
            "the control log in {} does not replay at seq {}: {} (run `cloud-agent control sync`)",
            store.dir().display(),
            e.seq,
            e.code_name()
        )
    })?;
    if let Some(marker) = marker {
        marker.check(&stored.log)?;
    }
    Ok(LinkedView {
        store: store.clone(),
        log: stored.log,
        state,
    })
}

/// `next` must contain the head of `current`: the guard never moves back.
fn ensure_forward(current: &VerifiedLog, next: &VerifiedLog) -> Result<()> {
    let head = current.head();
    match next.entry(head.seq) {
        None => bail!(
            "the control log on disk (seq {}) is behind the one in force (seq {}): refusing to move back",
            next.head().seq,
            head.seq
        ),
        Some(entry) if *entry.hash() != head.hash => bail!(
            "the control log on disk diverges from the one in force at seq {}",
            head.seq
        ),
        Some(_) => Ok(()),
    }
}

impl ControlGuard {
    fn with_mode(public_key: AgentKey, mode: Mode) -> Self {
        Self {
            id: NEXT_GUARD_ID.fetch_add(1, Ordering::Relaxed),
            public_key,
            mode: RwLock::new(mode),
        }
    }

    /// The guard of an agent without a control log.
    pub fn unlinked(public_key: impl Into<AgentKey>) -> Self {
        Self::with_mode(public_key.into(), Mode::Unlinked)
    }

    /// A linked guard from the store's verified log; it must be at or past `marker`.
    /// Reads without the lock and repairs nothing.
    pub fn load(
        store: ControlStore,
        public_key: impl Into<AgentKey>,
        marker: Option<&ControlMarker>,
    ) -> Result<Self> {
        let public_key = public_key.into();
        let stored = store
            .snapshot()?
            .ok_or_else(|| anyhow!("no control log in {}", store.dir().display()))?;
        let view = view_from(&store, public_key.clone(), stored, marker)?;
        Ok(Self::with_mode(public_key, Mode::Linked(Arc::new(view))))
    }

    pub fn public_key(&self) -> AgentKey {
        self.public_key.clone()
    }

    pub fn is_linked(&self) -> bool {
        matches!(*crate::sync::read(&self.mode), Mode::Linked(_))
    }

    /// Whether every transaction hash must be computed locally.
    pub fn strict(&self) -> bool {
        self.is_linked()
    }

    /// The last accepted control head; `None` while unlinked.
    pub fn head(&self) -> Option<HeadRef> {
        match &*crate::sync::read(&self.mode) {
            Mode::Unlinked => None,
            Mode::Linked(view) => Some(view.head()),
        }
    }

    /// The linked view in force.
    pub fn view(&self) -> Option<Arc<LinkedView>> {
        match &*crate::sync::read(&self.mode) {
            Mode::Unlinked => None,
            Mode::Linked(view) => Some(Arc::clone(view)),
        }
    }

    pub fn party(&self) -> Option<PartyId> {
        self.view().map(|v| v.state.agent_party().clone())
    }

    pub fn network(&self) -> Option<Network> {
        self.view().map(|v| v.state.network())
    }

    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    /// Re-reads the linked store under its lock and moves forward only.
    pub async fn reload(&self) -> Result<Reload> {
        match self.view() {
            None => Ok(Reload::Unchanged),
            Some(view) => self.advance(&view.store, None).await,
        }
    }

    /// [`Self::reload`] from `store`, which may also link an unlinked guard.
    pub async fn reload_from(
        &self,
        store: &ControlStore,
        marker: Option<&ControlMarker>,
    ) -> Result<Reload> {
        if let Some(view) = self.view() {
            ensure!(
                view.store == *store,
                "the guard is linked to {}, not {}",
                view.store.dir().display(),
                store.dir().display()
            );
        }
        self.advance(store, marker).await
    }

    async fn advance(&self, store: &ControlStore, marker: Option<&ControlMarker>) -> Result<Reload> {
        // The lock is held until the swap so reloads apply in order.
        let lock = store.lock().await?;
        let stored = store.load(&lock)?;
        let Some(stored) = stored else {
            if self.is_linked() {
                bail!(
                    "the control log in {} is missing; the agent stays linked: run \
                     `cloud-agent control restore`",
                    store.dir().display()
                );
            }
            return Ok(Reload::Unchanged);
        };
        let next = view_from(store, self.public_key.clone(), stored, marker)?;
        let mut mode = crate::sync::write(&self.mode);
        let from = match &*mode {
            Mode::Linked(current) => {
                ensure_forward(&current.log, &next.log)?;
                if current.head() == next.head() {
                    return Ok(Reload::Unchanged);
                }
                Some(current.head())
            }
            Mode::Unlinked => None,
        };
        let to = next.head();
        *mode = Mode::Linked(Arc::new(next));
        drop(mode);
        drop(lock);
        Ok(Reload::Advanced { from, to })
    }

    /// Consents to `spends`; no policy caps them.
    pub async fn authorize(&self, _spends: &[Spend<'_>]) -> Result<Authorization, Refusal> {
        Ok(Authorization::unrestricted(self.id))
    }

    /// Returns the spends of an authorization that was not used.
    pub async fn release(&self, _authorization: Authorization) {}

    /// The rules every intent must pass before the key is opened.
    pub(crate) fn check(&self, intent: &SigningIntent<'_>) -> Result<()> {
        match intent {
            SigningIntent::Jwt(input) => self.check_jwt(input),
            SigningIntent::Request(canonical) => {
                ensure!(
                    RequestKind::of(canonical).is_some(),
                    "signing refused: not a request the agent sends"
                );
                Ok(())
            }
            SigningIntent::FeeConsent {
                canonical,
                authorization,
            } => {
                self.check_authorization(authorization)?;
                ensure!(
                    FeeConsentKind::of(canonical).is_some(),
                    "signing refused: not a fee authorization"
                );
                Ok(())
            }
            SigningIntent::Transaction {
                hash,
                authorization,
            } => {
                self.check_authorization(authorization)?;
                ensure!(
                    hash.bytes().iter().any(|b| *b != 0),
                    "signing refused: a transaction hash must be 32 non-zero bytes"
                );
                ensure!(
                    !(hash.is_server_fallback() && self.strict()),
                    "signing refused: the transaction hash was not computed locally"
                );
                Ok(())
            }
            SigningIntent::Order(data) => {
                ensure!(
                    data.starts_with(ORDER_PREFIX) && data.ends_with(b"}"),
                    "signing refused: not an order"
                );
                Ok(())
            }
            SigningIntent::OnboardingMultihash(multihash) => {
                ensure!(
                    multihash.len() == ONBOARDING_MULTIHASH_LEN,
                    "signing refused: the onboarding multihash must be {ONBOARDING_MULTIHASH_LEN} bytes"
                );
                self.require_unlinked()
            }
            SigningIntent::RawCli(bytes) => {
                self.require_unlinked()?;
                check_raw_cli(bytes)
            }
            SigningIntent::ControlEntry(signable) => {
                let scheme = format!("scheme={SCHEME_CONTROL}\n");
                ensure!(
                    signable.purpose() == SignablePurpose::LogEntry
                        && signable.bytes().starts_with(scheme.as_bytes()),
                    "signing refused: not a control log entry"
                );
                Ok(())
            }
            SigningIntent::Receipt(signable) => self.check_receipt(signable),
            SigningIntent::HeadClaim(signable) => self.check_head_claim(signable),
            SigningIntent::SessionCert(canonical) => self.check_session_cert(canonical),
        }
    }

    /// Validates a 1-hour ML-DSA-65 session certificate (`v1` or `v2` composite) before opening the party key.
    fn check_session_cert(&self, canonical: &[u8]) -> Result<()> {
        let now = super::jwt::now_secs()?;
        if canonical.starts_with(b"scheme=silvana.agent-session.v2\n") {
            let cert = message_signing::agent_session::CompositeSessionCert::parse_canonical(
                canonical,
            )
            .map_err(|e| anyhow!("signing refused: invalid composite session certificate: {e}"))?;
            let Some((_, _, op_p384, op_mldsa)) = self.public_key.composite_parts() else {
                bail!("signing refused: v2 composite session certificate requires a composite party key");
            };
            let expected_op_p384 = message_signing::PartyPublicKey::from_bytes(op_p384)
                .map_err(|e| anyhow!("signing refused: invalid composite P-384 key: {e}"))?;
            let expected_op_mldsa = message_signing::PartyPublicKey::from_bytes(op_mldsa)
                .map_err(|e| anyhow!("signing refused: invalid composite ML-DSA-65 key: {e}"))?;
            ensure!(
                cert.op_p384_public_key == expected_op_p384
                    && cert.op_mldsa65_public_key == expected_op_mldsa,
                "signing refused: composite session certificate operational keys do not match this agent"
            );
            if let Some(view) = self.view() {
                ensure!(
                    cert.network == view.state.network().as_str()
                        && cert.party_id == view.state.agent_party().as_str(),
                    "signing refused: session certificate is for another party or network"
                );
            }
            ensure!(
                cert.not_before
                    >= now.saturating_sub(message_signing::agent_session::SESSION_CLOCK_SKEW_SECS)
                    && cert.not_before <= now.saturating_add(60),
                "signing refused: session certificate not_before is outside allowed clock skew"
            );
            return Ok(());
        }

        let cert = message_signing::agent_session::SessionCert::parse_canonical(canonical)
            .map_err(|e| anyhow!("signing refused: invalid session certificate: {e}"))?;
        let expected_pk = match self.public_key {
            AgentKey::Ed25519(raw) => message_signing::PartyPublicKey::Ed25519(raw),
            AgentKey::EcP384(spki) => message_signing::PartyPublicKey::EcP384(spki),
            AgentKey::MlDsa65(spki) => message_signing::PartyPublicKey::MlDsa65(spki),
            AgentKey::CompositeP384MlDsa65(_) => {
                bail!("signing refused: composite party key requires silvana.agent-session.v2");
            }
        };
        ensure!(
            cert.party_public_key == expected_pk,
            "signing refused: session certificate is for another party key"
        );
        if let Some(view) = self.view() {
            ensure!(
                cert.network == view.state.network().as_str()
                    && cert.party_id == view.state.agent_party().as_str(),
                "signing refused: session certificate is for another party or network"
            );
        }
        ensure!(
            cert.not_before >= now.saturating_sub(message_signing::agent_session::SESSION_CLOCK_SKEW_SECS)
                && cert.not_before <= now.saturating_add(60),
            "signing refused: session certificate not_before is outside allowed clock skew"
        );
        Ok(())
    }

    /// A receipt of this linked agent, for its own party, network and key: v1, or v2 or v3,
    /// which only an executed command (a swap, a burn) carries.
    fn check_receipt(&self, signable: &AgentSignable) -> Result<()> {
        let bytes = signable.bytes();
        ensure!(
            signable.purpose() == SignablePurpose::Receipt
                && [SCHEME_RECEIPT, SCHEME_RECEIPT_V2, SCHEME_RECEIPT_V3]
                    .iter()
                    .any(|scheme| bytes.starts_with(format!("scheme={scheme}\n").as_bytes())),
            "signing refused: not a receipt"
        );
        let any =
            AnyReceipt::decode(bytes).map_err(|_| anyhow!("signing refused: not a receipt"))?;
        let receipt = any.receipt();
        let view = self
            .view()
            .ok_or_else(|| anyhow!("signing refused: only a linked agent signs receipts"))?;
        ensure!(
            receipt.agent_key == self.public_key
                && receipt.agent_party == *view.state.agent_party()
                && receipt.network == view.state.network(),
            "signing refused: the receipt is for another agent"
        );
        ensure!(
            receipt.log_seq <= view.head().seq,
            "signing refused: the receipt names a seq beyond the accepted head"
        );
        Ok(())
    }

    /// A claim of exactly the head in force (an empty log while unlinked), for this key.
    fn check_head_claim(&self, signable: &AgentSignable) -> Result<()> {
        ensure!(
            signable.purpose() == SignablePurpose::HeadClaim
                && signable.bytes().starts_with(format!("scheme={SCHEME_HEAD}\n").as_bytes()),
            "signing refused: not a head claim"
        );
        let claim =
            HeadClaim::decode(signable.bytes()).map_err(|_| anyhow!("signing refused: not a head claim"))?;
        ensure!(
            claim.agent_key == self.public_key,
            "signing refused: the head claim is for another key"
        );
        match self.view() {
            None => ensure!(
                claim.head.is_none(),
                "signing refused: an unlinked agent claims only an empty log"
            ),
            Some(view) => ensure!(
                claim.agent_party == *view.state.agent_party()
                    && claim.network == view.state.network()
                    && claim.head == Some(view.head()),
                "signing refused: the head claim is not the accepted head"
            ),
        }
        Ok(())
    }

    fn check_authorization(&self, authorization: &Authorization) -> Result<()> {
        ensure!(
            authorization.issued_by(self.id),
            "signing refused: the authorization is for another key"
        );
        Ok(())
    }

    fn require_unlinked(&self) -> Result<()> {
        ensure!(
            !self.is_linked(),
            "signing refused: not allowed for a linked agent"
        );
        Ok(())
    }

    /// A JWT signing input: `header.claims`, EdDSA or ES384, carrying this key; linked tokens name
    /// the agent's party and carry the control head.
    fn check_jwt(&self, input: &[u8]) -> Result<()> {
        let mut parts = input.split(|b| *b == b'.');
        let (Some(header), Some(claims), None) = (parts.next(), parts.next(), parts.next()) else {
            bail!("signing refused: not a JWT");
        };
        let header = decode_segment(header)?;
        super::jwt::check_jwt_header(&header, &self.public_key)?;
        let claims = decode_segment(claims)?;
        ensure!(claims.is_object(), "signing refused: not a JWT");
        let seq = claims.get("ctl_seq");
        let head = claims.get("ctl_head");
        match self.view() {
            None => ensure!(
                seq.is_none() && head.is_none(),
                "signing refused: control head claims for an unlinked agent"
            ),
            Some(view) => {
                ensure!(
                    claims.get("sub").and_then(|v| v.as_str())
                        == Some(view.state.agent_party().as_str()),
                    "signing refused: a linked agent signs tokens only for its own party"
                );
                let expected = view.head();
                ensure!(
                    seq.and_then(|v| v.as_u64()) == Some(expected.seq)
                        && head.and_then(|v| v.as_str()) == Some(expected.hash.to_string().as_str()),
                    "signing refused: the token does not carry the control head"
                );
            }
        }
        Ok(())
    }
}

/// Bytes for the `sign` command: nothing the agent signs through another intent.
fn check_raw_cli(bytes: &[u8]) -> Result<()> {
    ensure!(
        bytes.len() != 32,
        "signing refused: 32 bytes may be a transaction hash"
    );
    ensure!(
        !bytes.starts_with(b"scheme=silvana.agent."),
        "signing refused: an agent control document"
    );
    ensure!(
        !bytes.starts_with(message_signing::agent_session::AGENT_SESSION_SCHEME_PREFIX),
        "signing refused: an agent session document"
    );
    ensure!(
        !bytes.starts_with(message_signing::agent_session::PARTY_DELEGATION_SCHEME_PREFIX),
        "signing refused: a party delegation document"
    );
    ensure!(
        !bytes.starts_with(b"msg_type="),
        "signing refused: an agent request or authorization"
    );
    ensure!(
        !(bytes.starts_with(b"eyJ") && bytes.contains(&b'.')),
        "signing refused: a JWT signing input"
    );
    Ok(())
}

fn decode_segment(segment: &[u8]) -> Result<serde_json::Value> {
    let raw = URL_SAFE_NO_PAD
        .decode(segment)
        .map_err(|_| anyhow!("signing refused: not a JWT"))?;
    serde_json::from_slice(&raw).map_err(|_| anyhow!("signing refused: not a JWT"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_control::{
        Capability, CapabilitySet, ControllerDescriptor, ControllerKey, EntryBuilder, Label,
        LinkDescriptor, LinkPurpose, Nonce16, OwnerAccount, RpPolicy, UtcTime,
    };
    use crate::config::{decode_party_private_key, derive_party_public_key};
    use crate::control_store::ControlEnv;
    use crate::secret::{CompositeSealedKey, SealedPartyKey};

    fn make_composite_signer(
        root_p384_priv: &str,
        root_mldsa_priv: &str,
        op_p384_priv: &str,
        op_mldsa_priv: &str,
    ) -> crate::signer::AgentSigner {
        let SealedPartyKey::EcP384(r_p384) = decode_party_private_key(root_p384_priv).unwrap()
        else {
            panic!("expected p384");
        };
        let r_mldsa = decode_party_private_key(root_mldsa_priv).unwrap();
        let SealedPartyKey::EcP384(o_p384) = decode_party_private_key(op_p384_priv).unwrap()
        else {
            panic!("expected p384");
        };
        let o_mldsa = decode_party_private_key(op_mldsa_priv).unwrap();
        let message_signing::PartyPublicKey::EcP384(root_p384_spki) =
            derive_party_public_key(&SealedPartyKey::EcP384(r_p384.clone())).unwrap()
        else {
            panic!("expected p384 spki");
        };
        let message_signing::PartyPublicKey::MlDsa65(root_mldsa65_spki) =
            derive_party_public_key(&r_mldsa).unwrap()
        else {
            panic!("expected mldsa spki");
        };
        let sealed = SealedPartyKey::from_composite(CompositeSealedKey {
            op_p384: o_p384,
            op_mldsa65: Box::new(o_mldsa),
            root_p384_spki,
            root_mldsa65_spki,
            root_p384: Some(r_p384),
            root_mldsa65: Some(Box::new(r_mldsa)),
        });
        crate::signer::resolve_with(&sealed, &ControlEnv::default()).unwrap()
    }

    #[tokio::test]
    async fn view_from_distinguishes_rotated_key_from_foreign_key_r4_6() {
        let (r_p384_priv, _) =
            crate::sign::generate_keypair_for_spec(message_signing::PartyKeySpec::EcP384).unwrap();
        let (r_mldsa_priv, _) =
            crate::sign::generate_keypair_for_spec(message_signing::PartyKeySpec::MlDsa65)
                .unwrap();
        let (op1_p384_priv, _) =
            crate::sign::generate_keypair_for_spec(message_signing::PartyKeySpec::EcP384).unwrap();
        let (op1_mldsa_priv, _) =
            crate::sign::generate_keypair_for_spec(message_signing::PartyKeySpec::MlDsa65)
                .unwrap();
        let (op2_p384_priv, _) =
            crate::sign::generate_keypair_for_spec(message_signing::PartyKeySpec::EcP384).unwrap();
        let (op2_mldsa_priv, _) =
            crate::sign::generate_keypair_for_spec(message_signing::PartyKeySpec::MlDsa65)
                .unwrap();

        let old_signer = make_composite_signer(
            r_p384_priv.as_str(),
            r_mldsa_priv.as_str(),
            op1_p384_priv.as_str(),
            op1_mldsa_priv.as_str(),
        );
        let new_signer = make_composite_signer(
            r_p384_priv.as_str(),
            r_mldsa_priv.as_str(),
            op2_p384_priv.as_str(),
            op2_mldsa_priv.as_str(),
        );
        let old_key = old_signer.public_key();
        let new_key = new_signer.public_key();
        let party = PartyId::parse(&format!(
            "comp-guard::{}",
            agent_control::namespace_for_key(old_key.as_bytes())
        ))
        .unwrap();

        let now = UtcTime::from_unix_secs(1_700_000_000).unwrap();
        let controller_key = ed25519_dalek::SigningKey::from_bytes(&[0x31; 32])
            .verifying_key()
            .to_bytes();
        let controller = ControllerDescriptor::new(
            ControllerKey::Ed25519(controller_key),
            Label::parse("Controller").unwrap(),
            CapabilitySet::of(&[Capability::Policy, Capability::Direct, Capability::Read]),
        )
        .unwrap();
        let descriptor = LinkDescriptor::new(
            Network::Devnet,
            LinkPurpose::Link,
            OwnerAccount::new(42).unwrap(),
            Some(party.clone()),
            Nonce16([0x31; 16]),
            now.checked_add_secs(86_400).unwrap(),
            vec![controller],
        )
        .unwrap();
        let desc_bytes = descriptor.encode().unwrap();
        let commitment = descriptor.commitment().unwrap();
        let state0 = ControlState::empty(Network::Devnet, party.clone(), old_key.clone());
        let link_pending = EntryBuilder::new(&state0)
            .link(
                &desc_bytes,
                &commitment,
                &RpPolicy::for_network(Network::Devnet),
                false,
                now,
            )
            .unwrap();
        let link_signed = old_signer.sign_control_entry(&link_pending).unwrap();

        let log1 = agent_control::verify_log(Network::Devnet, &party, &[link_signed.clone()])
            .unwrap();
        let state1 = replay(&log1, &agent_control::PolicyDocuments::default()).unwrap();
        let rot_pending = EntryBuilder::new(&state1)
            .rotate_agent_key(new_key.clone(), 2, now.checked_add_secs(60).unwrap())
            .unwrap();
        let rot_signed = old_signer
            .sign_control_rotation_entry(&rot_pending, &new_signer)
            .unwrap();

        let mut rand_bytes = [0u8; 8];
        let _ = rand::TryRng::try_fill_bytes(&mut rand::rngs::SysRng, &mut rand_bytes);
        let base = std::env::temp_dir().join(format!("guard-r4-6-{}", hex::encode(rand_bytes)));
        std::fs::create_dir_all(&base).unwrap();
        let store = ControlStore::open(&base, Network::Devnet, &party);
        let lock = store.lock().await.unwrap();
        store.append(&lock, &[link_signed, rot_signed], &[]).unwrap();
        let stored = store.load(&lock).unwrap().unwrap();
        drop(lock);

        // Current (post-rotation) key succeeds
        assert!(view_from(&store, new_key, stored.clone(), None).is_ok());

        // Pre-rotation key gets actionable restart error
        let rotated_err = view_from(&store, old_key, stored.clone(), None)
            .unwrap_err()
            .to_string();
        assert!(
            rotated_err.contains("rotated to a new key; restart the agent daemon to load the updated .env keys"),
            "{rotated_err}"
        );

        // Unrelated foreign key keeps the existing error
        let foreign_key = AgentKey::Ed25519([0x99; 32]);
        let foreign_err = view_from(&store, foreign_key, stored, None)
            .unwrap_err()
            .to_string();
        assert!(foreign_err.contains("belongs to another key"), "{foreign_err}");

        let _ = std::fs::remove_dir_all(&base);
    }
}
