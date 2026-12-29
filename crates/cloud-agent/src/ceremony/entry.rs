//! The control entry a ceremony carries: built when the request is prepared and, once the roots
//! have signed it, completed and uploaded before the ledger changes.

use std::io::Write;
use std::path::PathBuf;

use agent_control::{
    AgentKey, EntryBody, EntryBuilder, Hash32, HeadRef, LogEntry, Network, PartyId, SignedEntry,
    encode_composite_rotation_signature, encode_composite_signature,
};
use agent_logic::config::BaseConfig;
use agent_logic::control_store::{ControlEnv, ControlStore};
use agent_logic::signer::RemoteComposite;
use anyhow::{Result, anyhow, bail, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use orderbook_proto::signer::RootSignature;
use sha2::Digest as _;
use signing_gate::ceremony;
use signing_gate::record::{CeremonyKind, CeremonyRequest, CeremonyResponse, CeremonySignature, CeremonySubject, RootSlot};

use super::flow::{current_op_pair, new_op_pair};
use crate::control::{ControlContext, ControlRpc, link, pins, sync};

/// The platform parties a genesis's preparation showed, kept beside its request.
pub type ShownPins = std::collections::BTreeMap<String, Option<String>>;

/// What prepare does for an agent that is not linked in agent control.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unlinked {
    /// The request carries no entry.
    Skip,
    /// The ceremony is refused.
    Refuse,
}

/// The agent's control log, as a ceremony reaches it.
pub struct Control {
    pub config: BaseConfig,
    pub env: ControlEnv,
    pub env_file: Option<PathBuf>,
    /// In an op recovery, whose config is the pending pair's: the key of the pair it replaces, which
    /// the log still ends under.
    pub recovers: Option<AgentKey>,
}

impl Control {
    async fn open(&self) -> Result<(ControlContext, ControlRpc)> {
        let (config, env_file) = (self.config.clone(), self.env_file.clone());
        let ctx = match &self.recovers {
            None => ControlContext::open(config, &self.env, env_file).await?,
            Some(lost) => ControlContext::open_for_recovery(config, &self.env, env_file, lost)?,
        };
        let rpc = ControlRpc::connect(&ctx.config).await.map_err(|e| anyhow!("{e}"))?;
        Ok((ctx, rpc))
    }

    fn store(&self, network: Network, party: &PartyId) -> Result<ControlStore> {
        let env = crate::control::control_env(&self.config, self.env.clone());
        ControlStore::locate(&env, network, party)
    }

    /// Whether the local log holds `target`. It is read without attaching, and holds an entry the
    /// roots signed only once the rpc accepted it.
    fn holds(&self, network: Network, party: &PartyId, target: HeadRef) -> Result<bool> {
        Ok(self.store(network, party)?.snapshot()?.is_some_and(|stored| {
            stored
                .log
                .entry(target.seq)
                .is_some_and(|entry| *entry.hash() == target.hash)
        }))
    }

    /// Whether this agent has a local control log; in a recovery, whether the rpc holds one that
    /// does not end under the pending pair yet.
    pub async fn is_linked(&self, network: Network, party: &PartyId, out: &mut dyn Write) -> Result<bool> {
        if self.recovers.is_some() {
            let (ctx, rpc) = self.open().await?;
            if !sync::take_log(&ctx, &rpc, out).await? {
                return Ok(false);
            }
        }
        Ok(self.store(network, party)?.snapshot()?.is_some())
    }

    /// The entry rotating a linked agent to `new_key` at `serial`, made now.
    pub async fn rotation_entry(
        &self,
        new_key: AgentKey,
        serial: u32,
        unlinked: Unlinked,
        out: &mut dyn Write,
    ) -> Result<Option<Vec<u8>>> {
        let (ctx, rpc) = self.open().await?;
        if self.recovers.is_some() && !sync::take_log(&ctx, &rpc, out).await? {
            return Ok(None);
        }
        let prepared = sync::prepare_change(&ctx, &rpc, out).await?;
        if !prepared.state.is_linked() {
            return match unlinked {
                Unlinked::Skip => Ok(None),
                Unlinked::Refuse => bail!(
                    "refusing to rotate the roots of an agent not linked in agent control: its first control \
                     entry must be signed by the genesis roots. Link it first (a genesis ceremony, `cloud-agent \
                     ceremony run --code LNK-<code>`), or pass --allow-unlinked-root-rotation if it will never \
                     be linked"
                ),
            };
        }
        let now = rpc.checked_now()?;
        let pending = EntryBuilder::new(&prepared.state)
            .rotate_agent_key(new_key, u64::from(serial), now)
            .map_err(|e| link::build_refusal(&e))?;
        drop(prepared);
        Ok(Some(pending.signable().bytes().to_vec()))
    }

    /// The first entry, from the owner's link code, and the pins its preparation showed.
    pub async fn genesis_entry(&self, code: &str, out: &mut dyn Write) -> Result<(Vec<u8>, ShownPins)> {
        let (ctx, rpc) = self.open().await?;
        let (entry, offer) = link::genesis_entry(&ctx, &rpc, out, code).await?;
        let shown = offer.into_iter().map(|(key, value)| (key.to_owned(), value)).collect();
        Ok((entry.signable().bytes().to_vec(), shown))
    }

    /// Completes the request's entry with the roots' and the signer's halves and uploads it. A re-run
    /// resumes an upload left pending and skips an entry the local log holds. `shown`: a genesis's pins.
    pub async fn finish_entry(
        &self,
        remote: &RemoteComposite,
        request: &CeremonyRequest,
        response: &CeremonyResponse,
        shown: Option<&ShownPins>,
        out: &mut dyn Write,
    ) -> Result<()> {
        let Some(bytes) = ceremony::entry_bytes(request)? else {
            return Ok(());
        };
        let entry = LogEntry::decode(&bytes)
            .map_err(|e| anyhow!("the request's control entry does not decode: {}", e.code_name()))?;
        let target = HeadRef {
            seq: entry.seq(),
            hash: Hash32(sha2::Sha256::digest(&bytes).into()),
        };
        let held_already = |out: &mut dyn Write| {
            let _ = writeln!(out, "The control log holds the entry at seq {} already.", target.seq);
            Ok(())
        };
        if self.holds(entry.network(), entry.agent_party(), target)? {
            return held_already(out);
        }
        let (ctx, rpc) = self.open().await?;
        if self.recovers.is_some() {
            sync::take_log(&ctx, &rpc, out).await?;
            if self.holds(entry.network(), entry.agent_party(), target)? {
                return held_already(out);
            }
        }
        let offer = match ctx.env_file.as_deref() {
            Some(env_file) if target.seq == 1 => {
                let offer = pins::for_link(env_file, &ctx.config.orderbook_grpc_url).await;
                ensure_pins_shown(&offer, shown)?;
                offer
            }
            _ => Vec::new(),
        };
        let lock = ctx.store.lock().await?;
        let resumed = ctx
            .store
            .pending(&lock)?
            .map(|pending| pending.entry)
            .filter(|pending| *pending.hash() == target.hash);
        let (lock, signed) = match resumed {
            Some(signed) => (lock, signed),
            None => {
                drop(lock);
                let prepared = sync::prepare_change(&ctx, &rpc, out).await?;
                ensure_follows(&entry, prepared.head())?;
                sync::ensure_root_signed_time_left(&entry, rpc.checked_now()?.unix_secs())?;
                let signed = completed(remote, request, response, &bytes)?;
                (prepared.into_lock(), signed)
            }
        };
        let head = sync::upload_root_signed(&ctx, &rpc, lock, &signed, out).await?;
        if head.seq == 1 {
            link::write_signed_times(out, signed.entry());
            if let Some(env_file) = ctx.env_file.as_deref() {
                pins::write_after_link(out, env_file, &offer);
            }
            let _ = writeln!(
                out,
                "Linked at seq 1. Party fingerprint (the Agent page shows the same): {}",
                link::party_fingerprint(&ctx.party)
            );
        }
        Ok(())
    }
}

/// Refuses a genesis whose pins are not the ones its preparation showed: the agent config changed.
pub fn ensure_pins_shown(offer: &[(&'static str, Option<String>)], shown: Option<&ShownPins>) -> Result<()> {
    if offer.is_empty() {
        return Ok(());
    }
    let shown = shown.ok_or_else(|| {
        anyhow!("the platform parties shown when the genesis was prepared are not kept beside its request: prepare it again")
    })?;
    for (key, value) in offer {
        ensure!(
            shown.get(*key).is_some_and(|kept| kept == value),
            "the agent config names {key} otherwise than when the genesis was prepared: check the platform \
             parties, then prepare the genesis again"
        );
    }
    Ok(())
}

/// Refuses an entry that does not follow `head`: another entry landed since it was prepared.
pub fn ensure_follows(entry: &LogEntry, head: Option<HeadRef>) -> Result<()> {
    let (seq, prev) = match head {
        Some(head) => (head.seq.checked_add(1), head.hash),
        None => (Some(1), Hash32([0; 32])),
    };
    ensure!(
        Some(entry.seq()) == seq && *entry.prev() == prev,
        "the control log moved since the request was prepared (it is at {}): prepare the ceremony again",
        head.map_or_else(|| "no entry".to_string(), |head| format!("seq {}", head.seq))
    );
    Ok(())
}

fn decode(field: &str, value: &str) -> Result<Vec<u8>> {
    STANDARD.decode(value).map_err(|_| anyhow!("{field} is not base64"))
}

fn entry_signature<'a>(response: &'a CeremonyResponse, slot: RootSlot, covers: &str) -> Result<&'a CeremonySignature> {
    response
        .signatures
        .iter()
        .find(|s| s.subject == CeremonySubject::ControlEntry && s.signer == slot && s.covers.eq_ignore_ascii_case(covers))
        .ok_or_else(|| anyhow!("the response lacks the {slot:?} roots' signature over the control entry"))
}

/// The current roots' signature over the entry `bytes`, which the signer checks before its half.
pub fn root_signature(response: &CeremonyResponse, bytes: &[u8]) -> Result<RootSignature> {
    let hash = sha2::Sha256::digest(bytes).to_vec();
    let signature = entry_signature(response, RootSlot::Current, &hex::encode(&hash))?;
    Ok(RootSignature {
        hash,
        p384_der: decode("p384_der_b64", &signature.p384_der_b64)?,
        mldsa65: decode("mldsa65_b64", &signature.mldsa65_b64)?,
    })
}

fn composite(p384_der: &[u8], mldsa65: &[u8]) -> Result<Vec<u8>> {
    encode_composite_signature(p384_der, mldsa65).map_err(|_| anyhow!("a signature over the control entry is malformed"))
}

/// The entry `bytes` signed by the current roots and by `op_half`, the operational pair's (P-384 DER,
/// ML-DSA-65); without it, by the new roots of a root rotation. It must verify as the log checks it.
pub fn assemble(response: &CeremonyResponse, bytes: &[u8], op_half: Option<(Vec<u8>, Vec<u8>)>) -> Result<SignedEntry> {
    let covers = hex::encode(sha2::Sha256::digest(bytes));
    let roots = |slot| {
        let signature = entry_signature(response, slot, &covers)?;
        composite(
            &decode("p384_der_b64", &signature.p384_der_b64)?,
            &decode("mldsa65_b64", &signature.mldsa65_b64)?,
        )
    };
    let first = roots(RootSlot::Current)?;
    let second = match op_half {
        Some((p384_der, mldsa65)) => composite(&p384_der, &mldsa65)?,
        None => roots(RootSlot::Pending)?,
    };
    let signature = encode_composite_rotation_signature(&first, &second)
        .map_err(|_| anyhow!("the signatures over the control entry do not encode"))?;
    let signed = SignedEntry::new(bytes.to_vec(), signature)
        .map_err(|e| anyhow!("the control entry does not decode: {}", e.code_name()))?;
    let entry = signed.entry();
    let next = match entry.body() {
        EntryBody::RotateAgentKey(body) => &body.new_agent_key,
        _ => entry.agent_key(),
    };
    entry
        .agent_key()
        .verify_rotation(next, signed.bytes(), signed.signature())
        .map_err(|_| anyhow!("the signatures over the control entry do not verify under its keys"))?;
    Ok(signed)
}

/// The entry with the signer's half for a genesis or an op rotation; a root rotation's response
/// holds both halves.
fn completed(
    remote: &RemoteComposite,
    request: &CeremonyRequest,
    response: &CeremonyResponse,
    bytes: &[u8],
) -> Result<SignedEntry> {
    let op_half = match request.kind {
        CeremonyKind::Genesis => {
            Some(remote.sign_genesis_entry(bytes, root_signature(response, bytes)?, &current_op_pair(request)?)?)
        }
        CeremonyKind::OpRotation | CeremonyKind::OpRecovery => {
            Some(remote.sign_rotation_entry(bytes, root_signature(response, bytes)?, &new_op_pair(request)?)?)
        }
        CeremonyKind::RootRotation => None,
        other => bail!("a {} carries no control entry", other.as_str()),
    };
    assemble(response, bytes, op_half)
}
