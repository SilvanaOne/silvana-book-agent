//! `cloud-agent ceremony find-party`: asks the rpc for the party of a root key, checks the answer
//! here, and writes the file that a recovery starts from. No agent, key or login is needed.

use std::io::Write;
use std::path::Path;

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use message_signing::PartyPublicKey;
use orderbook_proto::ledger::GetServiceInfoRequest;
use orderbook_proto::ledger::d_app_provider_service_client::DAppProviderServiceClient;
use orderbook_proto::orderbook::agent_session_service_client::AgentSessionServiceClient;
use orderbook_proto::orderbook::{CompositePublicKeys, GetPartyByRootKeysRequest, get_party_by_root_keys_request};
use signing_gate::found::{FoundParty, check_party_start};
use tx_verifier::Synchronizer;

use super::airgap::RootPub;
use super::flow;

/// What names the party.
pub enum By {
    /// Its root pair, P-384 first.
    Roots(Box<[PartyPublicKey; 2]>),
    /// The start of its id.
    Start(String),
}

impl By {
    /// By the root's public file or by the start of the party's id.
    pub fn new(root_pub: Option<&Path>, party_start: Option<&str>) -> Result<Self> {
        match (root_pub, party_start) {
            (Some(path), None) => {
                let public: RootPub = serde_json::from_slice(&flow::read_document(path)?)
                    .map_err(|e| anyhow!("{} is not a public root file: {e}", path.display()))?;
                Ok(Self::Roots(Box::new(public.public_keys()?)))
            }
            (None, Some(start)) => {
                check_party_start(start)?;
                Ok(Self::Start(start.to_owned()))
            }
            _ => bail!("give --root-pub or --party-start"),
        }
    }

    fn request(&self) -> GetPartyByRootKeysRequest {
        use get_party_by_root_keys_request::By as Asked;
        let by = match self {
            Self::Roots(roots) => {
                let [p384, mldsa65] = roots.as_ref();
                Asked::RootKeys(CompositePublicKeys {
                    p384_spki: p384.as_bytes().to_vec(),
                    mldsa65_spki: mldsa65.as_bytes().to_vec(),
                })
            }
            Self::Start(start) => Asked::PartyIdPrefix(start.clone()),
        };
        GetPartyByRootKeysRequest { by: Some(by) }
    }

    /// `found` is a party that was asked for.
    fn check(&self, found: &FoundParty) -> Result<()> {
        match self {
            Self::Roots(roots) => {
                ensure!(found.root_keys.public_keys()? == **roots, "{} has other roots than were asked for", found.party_id);
            }
            Self::Start(start) => {
                ensure!(found.party_id.starts_with(start), "{} does not start with {start}", found.party_id);
            }
        }
        Ok(())
    }
}

/// The synchronizer the server names is the one `network` pins; on a network that pins none, it is
/// not another network's.
fn check_synchronizer(network: &str, named: &str) -> Result<()> {
    let runs_on = |network: &str| Synchronizer::for_network(network, named) != Synchronizer::Unknown;
    let elsewhere = ["mainnet", "testnet"].into_iter().any(|other| other != network && runs_on(other));
    ensure!(
        !named.trim().is_empty() && runs_on(network) && !elsewhere,
        "the server runs on synchronizer {named:?}, which is not {network}'s"
    );
    Ok(())
}

fn describe(found: &FoundParty, synchronizer: &str, out: &mut dyn Write) -> Result<()> {
    writeln!(out, "Found {} on {} ({})", found.party_id, found.network, synchronizer.escape_debug())?;
    writeln!(out, "  serials:   namespace {}, hosting {}", found.dnd_serial, found.ptp_serial)?;
    for host in &found.hosting.hosts {
        let role = if host.permission == 2 { "confirms" } else { "observes" };
        let adding = if host.onboarding { ", still being added" } else { "" };
        writeln!(out, "  host:      {} ({role}{adding})", host.participant_uid)?;
    }
    writeln!(out, "  threshold: {} must confirm", found.hosting.confirmation_threshold)?;
    writeln!(
        out,
        "The party's namespace belongs to these roots (root links checked: {}).",
        found.root_links.len()
    )?;
    Ok(())
}

/// Asks the server at `rpc`; `false` when it knows no such party.
pub async fn find(rpc: &str, network: &str, by: &By, file: &Path, out: &mut (dyn Write + Send)) -> Result<bool> {
    let (channel, _) = crate::connect_for_onboarding(rpc, Some(network)).await?;
    let info = DAppProviderServiceClient::new(channel.clone())
        .get_service_info(GetServiceInfoRequest {})
        .await
        .context("GetServiceInfo RPC failed")?
        .into_inner();
    check_synchronizer(network, &info.synchronizer_id)?;
    let answer = AgentSessionServiceClient::new(channel)
        .get_party_by_root_keys(by.request())
        .await
        .context("GetPartyByRootKeys RPC failed")?
        .into_inner();
    let mut parties = Vec::new();
    for party in answer.parties {
        let found = FoundParty::from_answer(network, party);
        found.check().and_then(|()| by.check(&found)).context("the server's answer is refused")?;
        parties.push(found);
    }
    match (parties.as_slice(), by) {
        ([], By::Roots(_)) => {
            writeln!(out, "No party on {network} has these roots now; roots replaced by a rotation find none.")?;
            Ok(false)
        }
        ([], By::Start(start)) => {
            writeln!(out, "No party on {network} has an id that starts with {start}; for a rotated root key give --root-pub.")?;
            Ok(false)
        }
        ([found], _) => {
            let mut json = serde_json::to_vec_pretty(found)?;
            json.push(b'\n');
            flow::keep_in(None, file, &json)?;
            describe(found, &info.synchronizer_id, out)?;
            writeln!(out, "Wrote {}, from which the signer's recovery record is made.", file.display())?;
            Ok(true)
        }
        (several, _) => {
            for found in several {
                writeln!(out, "{}", found.party_id)?;
            }
            bail!("{} parties fit: name one with --party-start, by more of its id", several.len())
        }
    }
}

/// Finds the party of `network` by its root key's public file or by the start of its id and writes
/// `file`, never over another document; `false` when there is no such party.
pub async fn run(network: &str, root_pub: Option<&Path>, party_start: Option<&str>, file: &Path) -> Result<bool> {
    let by = By::new(root_pub, party_start)?;
    let target = crate::OnboardTarget::resolve(Some(network), None)?;
    find(&target.rpc, network, &by, file, &mut std::io::stdout()).await
}

#[cfg(test)]
mod tests;
