//! A new proof key for a ledger service, certified by a root key that agents know for its network.
//! With it the ledger service vouches for its rpc (see [`message_signing::rpc_proof`]).

use std::io::Write;

use agent_logic::clock;
use agent_logic::secret::Zeroizing;
use agent_logic::signer::root_seed::{self, RootSeed};
use anyhow::{Context as _, Result, bail, ensure};
use message_signing::encode_composite_p384_mldsa65_signature;
use message_signing::ledger_roots::LedgerRoot;
use message_signing::rpc_proof::{
    self, CompositeKeyPair, CompositePublicKey, LEDGER_PROOF_VAR, LedgerProof, ProofCertificate,
};
use signing_gate::ceremony::utc_text;

use super::clipboard::{Clipboard, Emptied, TakenBack};
use super::{NO_TERMINAL, cross_check, hidden, paste_root};
use crate::control::prompt::{Prompter, Yes, confirm_typed};

const VALID_DAYS: u64 = 365;
const VALID_SECS: u64 = VALID_DAYS * 24 * 3600;
pub(super) const VOID_LINE: &str =
    "a new LEDGER_PROOF line that is not in the env file yet is void: run the command again";

/// Makes a proof key for the ledger service of `network` and has one of the `roots` of that network,
/// pasted hidden, certify it from now on. Key and certificate go to the clipboard only, as one line of
/// the ledger service's env file, and are taken back once the line is in the file.
pub async fn ledger_key(
    network: &str,
    roots: &[LedgerRoot],
    prompter: &dyn Prompter,
    clipboard: &dyn Clipboard,
    out: &mut (dyn Write + Send),
) -> Result<()> {
    ensure!(prompter.interactive(), NO_TERMINAL);
    // Before any check: the key may be on the clipboard already.
    let emptied = Emptied(clipboard);
    let from = clock::now_secs();
    summarize(network, roots, from, out)?;
    confirm_typed(prompter, out, &format!("sign ledger key {network}"), Yes::Refused).await?;
    let root = paste_root(&format!("a root key of {network}"), None, prompter, clipboard, out).await?;
    let (line, certificate) = certified_line(&root, network, roots, from)?;
    drop(root);
    drop(emptied);

    let until = utc_text(certificate.not_after);
    writeln!(out, "Signed.")?;
    writeln!(out, "  network:     {}", certificate.network)?;
    writeln!(out, "  valid:       from {} until {until}", utc_text(certificate.not_before))?;
    writeln!(out, "  proof key:   {}", short_key(&certificate.proof_key)?)?;
    hand_over(&line, prompter, clipboard, out).await.context(VOID_LINE)?;
    writeln!(out, "The line is no longer on the clipboard. Start the ledger service again with this env file.")?;
    writeln!(out, "Never go back to an older env file: agents that have seen the new certificate refuse the old one.")?;
    writeln!(out, "Run this command again before {until}.")?;
    Ok(())
}

/// Shows what is signed once it is confirmed.
fn summarize(network: &str, roots: &[LedgerRoot], from: u64, out: &mut dyn Write) -> Result<()> {
    // As the password manager has them: the name of a root key's entry ends in its namespace's start.
    let entries: Vec<String> = roots
        .iter()
        .filter(|root| root.network == network)
        .map(|root| format!("1220{}", hex::encode(root.sha256.get(..4).unwrap_or_default())))
        .collect();
    ensure!(!entries.is_empty(), "this release knows no root key for the network {network}");
    let until = from.saturating_add(VALID_SECS);
    writeln!(out, "Certificate of a new proof key, with which the ledger service vouches for its rpc")?;
    writeln!(out, "  network:     {network}")?;
    writeln!(out, "  proof key:   a new one, made on this machine")?;
    writeln!(out, "  valid:       from now, {}, for {VALID_DAYS} days until {}", utc_text(from), utc_text(until))?;
    writeln!(out, "  replaces:    the certificate before it, which agents refuse once they have seen this one")?;
    writeln!(out, "  signed by:   the root key whose entry's name ends in {}", entries.join(" or "))?;
    writeln!(out, "Stop here if this machine's clock is wrong: agents take the certificate by these times.")?;
    Ok(())
}

/// The env file's line for a new proof key, certified by `root` from `from` on, and its certificate.
fn certified_line(
    root: &RootSeed,
    network: &str,
    roots: &[LedgerRoot],
    from: u64,
) -> Result<(Zeroizing<String>, ProofCertificate)> {
    let public = known_root(root, network, roots)?;
    let (mut scalar, mut seed) = (Zeroizing::new([0u8; 48]), Zeroizing::new([0u8; 32]));
    root_seed::draw_secrets(&mut scalar, &mut seed)?;
    let proof_key = CompositeKeyPair::from_secrets(&scalar, &seed)?.public().clone();
    let certificate = rpc_proof::new_certificate(network, public, proof_key, from, VALID_SECS)?;
    let hash = rpc_proof::signing_hash(&certificate);
    let (p384_der, mldsa65) = root.sign(&hash)?;
    cross_check(root, &hash, &p384_der, &mldsa65)?;
    let signature = encode_composite_p384_mldsa65_signature(&p384_der, &mldsa65)?;
    let value = LedgerProof::encode(&scalar, &seed, &certificate, &signature)?;
    // Read as the ledger service reads it.
    let certificate = LedgerProof::parse(&value, network, roots)?.certificate().clone();

    let length = LEDGER_PROOF_VAR.len().saturating_add(1).saturating_add(value.len());
    let mut line = Zeroizing::new(String::with_capacity(length));
    line.push_str(LEDGER_PROOF_VAR);
    line.push('=');
    line.push_str(&value);
    Ok((line, certificate))
}

/// The public half of `root`, if it is one of the `roots` of `network`.
fn known_root(root: &RootSeed, network: &str, roots: &[LedgerRoot]) -> Result<CompositePublicKey> {
    let [p384, mldsa65] = root.public_keys();
    let public = CompositePublicKey::new(p384, mldsa65)?;
    let hash = public.root_sha256()?;
    let known: Vec<&str> = roots.iter().filter(|root| root.sha256 == hash).map(|root| root.network).collect();
    if known.contains(&network) {
        return Ok(public);
    }
    let known = if known.is_empty() { "no network".to_owned() } else { known.join(" and ") };
    bail!(
        "nothing was signed: this is not a root key of {network}. Namespace: {}, which this release knows for {known}",
        root.namespace()?
    )
}

/// The first 8 bytes of what would name the pair if it were a root.
fn short_key(key: &CompositePublicKey) -> Result<String> {
    Ok(hex::encode(key.root_sha256()?.get(..8).unwrap_or_default()))
}

/// Has the line put into the env file: on the clipboard until that is done, and then no more.
async fn hand_over(
    line: &str,
    prompter: &dyn Prompter,
    clipboard: &dyn Clipboard,
    out: &mut (dyn Write + Send),
) -> Result<()> {
    let taken_back = TakenBack { clipboard, text: line };
    clipboard.put(line)?;
    writeln!(out, "The new {LEDGER_PROOF_VAR} line is on the clipboard.")?;
    writeln!(out, "In the ledger service's env file, put it in place of the old {LEDGER_PROOF_VAR} line and save the file.")?;
    while !hidden("Press Return here once that is done: ", prompter, out).await?.trim().is_empty() {
        writeln!(out, "That came to this terminal. The line belongs in the env file.")?;
    }
    taken_back.now()
}
