//! The offline side of a root ceremony: making a root key, signing a request, checking an op-cert bundle.
//! Also the yearly certificate of a ledger service's proof key.
//! A root key passes through the clipboard to and from a password manager; no file or output holds it.

use std::ffi::c_int;
use std::fs;
use std::io::{ErrorKind, Read as _, Write};
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use agent_control::{EntryBody, LogEntry, PartyId, UtcTime};
use agent_logic::secret::Zeroizing;
use agent_logic::signer::root_seed::{self, RootSeed, SEED_RECORD_LEN};
use agent_logic::signer::session::OpCertBundle;
use anyhow::{Context as _, Result, anyhow, bail, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use clap::Subcommand;
use message_signing::ledger_roots::{LEDGER_ROOTS, LedgerRoot};
use message_signing::{PartyKeySpec, PartyPublicKey};
use serde::{Deserialize, Serialize};
use signing_gate::ceremony::{self, RecoveryStage, Signable};
use signing_gate::request::MAX_CEREMONY_JSON_BYTES;
use signing_gate::record::{
    CEREMONY_SCHEMA, CeremonyKind, CeremonyRequest, CeremonyResponse, CeremonySignature, CeremonySubject, Hosting,
    PartyRecord, RootSlot, document_sha256, spki,
};

use crate::control::prompt::{PROMPT_TIMEOUT, Prompter, Terminal, Yes, confirm_typed};

mod clipboard;
mod ledger_key;
mod session;

pub use clipboard::Clipboard;
use clipboard::{Emptied, SystemClipboard};
pub use ledger_key::ledger_key;
pub use session::{root_pub, session};

/// Public files of a root folder.
pub const ROOT_PUB_FILE: &str = "root-pub.json";
pub const NEXT_ROOT_PUB_FILE: &str = "next-root-pub.json";

const MAX_PUBLIC_FILE_BYTES: u64 = 1 << 20;
const KEY_TRIES: usize = 3;
const NO_TERMINAL: &str = "no terminal: a root key is pasted on one only, never read from a file or a pipe";
/// Typed at the hidden prompt to have a new key copied once more.
const AGAIN: &str = "again";
const VOID_KEY: &str = "nothing was written and this key is void: delete its entry if you saved it";

/// Ends the help of each airgap command, which lists the options of an agent too.
const NOT_HERE: &str = "The options of an agent, such as --private-key and --env-file, are refused here.";

/// Subcommands under `cloud-agent airgap`; they never use the network.
#[derive(Subcommand, Debug, Clone)]
#[command(after_help = NOT_HERE)]
pub enum AirgapCommands {
    /// Make a root key, have it saved in the password manager through the clipboard, and write its
    /// public file once the key is pasted back
    #[command(after_help = NOT_HERE)]
    InitRoot {
        /// Folder of the public file; the file is never replaced
        #[arg(long, default_value = "roots")]
        dir: PathBuf,
        /// The party's name, the part of its id before `::`; the key's entry in the password manager
        /// is named after it
        #[arg(long)]
        name: String,
        /// Make the key a root rotation moves to: its public file is next-root-pub.json
        #[arg(long)]
        next: bool,
    },
    /// Show what a ceremony request changes, and sign it once its phrase is typed and the root key is
    /// pasted, hidden; a root rotation asks for the new root key too
    #[command(after_help = NOT_HERE)]
    Sign {
        /// The request file
        #[arg(long = "in", value_name = "FILE")]
        input: PathBuf,
        /// The response file to write; an existing file is never replaced
        #[arg(long, value_name = "FILE")]
        out: PathBuf,
    },
    /// Sign, with a root key pasted once, each request-*.json that comes to a folder such as a USB
    /// stick's, once it is shown and its phrase is typed; Enter, Ctrl-C or 4 hours end it
    #[command(after_help = NOT_HERE)]
    Session {
        /// The folder of root-pub.json, the requests and the response-*.json files written for them;
        /// it may go and come back
        #[arg(long)]
        dir: PathBuf,
        /// First make the root key of a new party of this name, as init-root does
        #[arg(long, value_name = "NAME")]
        new: Option<String>,
    },
    /// Write the public file of a root key that is pasted, hidden, and show its fingerprints
    #[command(after_help = NOT_HERE)]
    RootPub {
        /// The folder root-pub.json is written to; one of another key is refused
        #[arg(long)]
        dir: PathBuf,
        /// Also say whether the key founded this party
        #[arg(long, value_name = "PARTY ID")]
        party: Option<String>,
    },
    /// Check an op-cert bundle's chain from the party's namespace to the roots that signed it
    #[command(after_help = NOT_HERE)]
    VerifyBundle {
        /// The bundle (op-cert.json)
        #[arg(long, value_name = "FILE")]
        bundle: PathBuf,
        /// A root folder's public file: the bundle must be signed by those roots
        #[arg(long, value_name = "FILE")]
        root_pub: Option<PathBuf>,
    },
    /// Make a new proof key for a ledger service, certify it for a year with a root key that is pasted,
    /// hidden, and put both on the clipboard as the LEDGER_PROOF line of its env file
    #[command(after_help = NOT_HERE)]
    LedgerKey {
        /// The ledger service's network; only a root key that this release knows for it is taken
        #[arg(long, value_parser = ["mainnet", "testnet", "devnet"])]
        network: String,
    },
}

/// Runs an airgap command on this terminal.
pub async fn run(command: AirgapCommands) -> Result<()> {
    run_with(command, SystemClipboard::find, LEDGER_ROOTS).await
}

/// A stop ends the command as an error, so the terminal is put back and the clipboard emptied.
async fn run_with<C: Clipboard>(
    command: AirgapCommands,
    clipboard: impl FnOnce() -> Result<C>,
    ledger_roots: &[LedgerRoot],
) -> Result<()> {
    let left = match &command {
        AirgapCommands::InitRoot { .. } => VOID_KEY,
        AirgapCommands::Session { new: Some(_), .. } => {
            "the key is no longer in memory; if root-pub.json was not written, it is void: delete its entry"
        }
        AirgapCommands::Session { new: None, .. } => "the key is no longer in memory; answers written before stay",
        AirgapCommands::LedgerKey { .. } => ledger_key::VOID_LINE,
        _ => "nothing was written",
    };
    let work = async {
        let mut out = std::io::stdout();
        match command {
            AirgapCommands::InitRoot { dir, name, next } => {
                init_root(&dir, &name, next, &Terminal, &clipboard()?, &mut out).await.map(|_| ())
            }
            AirgapCommands::Sign { input, out: response } => {
                sign(&input, &response, &Terminal, &clipboard()?, &mut out).await.map(|_| ())
            }
            AirgapCommands::Session { dir, new } => {
                session(&dir, new.as_deref(), &Terminal, &clipboard()?, &mut out).await
            }
            AirgapCommands::RootPub { dir, party } => {
                root_pub(&dir, party.as_deref(), &Terminal, &clipboard()?, &mut out).await.map(|_| ())
            }
            AirgapCommands::VerifyBundle { bundle, root_pub } => verify_bundle(&bundle, root_pub.as_deref(), &mut out),
            AirgapCommands::LedgerKey { network } => {
                ledger_key(&network, ledger_roots, &Terminal, &clipboard()?, &mut out).await
            }
        }
    };
    tokio::select! {
        biased;
        stop = stopped() => {
            stop.context("stop signals cannot be watched")?;
            bail!("stopped: {left}")
        }
        // An error may quote a file that comes from another machine.
        done = work => done.map_err(|e| anyhow!(shown(&format!("{e:#}")))),
    }
}

const SIGTSTP: c_int = if cfg!(target_os = "macos") { 18 } else { 20 };

/// Ctrl-C, SIGTERM, a closed terminal, Ctrl-\ or Ctrl-Z.
async fn stopped() -> std::io::Result<()> {
    use tokio::signal::unix::{SignalKind, signal};
    let (mut hangup, mut quit) = (signal(SignalKind::hangup())?, signal(SignalKind::quit())?);
    let mut suspend = signal(SignalKind::from_raw(SIGTSTP))?;
    tokio::select! {
        stop = agent_logic::runner::stop_signal() => stop,
        _ = hangup.recv() => Ok(()),
        _ = quit.recv() => Ok(()),
        _ = suspend.recv() => Ok(()),
    }
}

/// The public half of a root pair, safe to copy online.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RootPub {
    pub p384_spki: String,
    pub mldsa65_spki: String,
    pub p384_fingerprint: String,
    pub mldsa65_fingerprint: String,
    pub namespace: String,
}

impl RootPub {
    fn of(root: &RootSeed) -> Result<Self> {
        let [p384, mldsa65] = root.public_keys();
        Ok(Self {
            p384_spki: hex::encode(root.p384_spki()),
            mldsa65_spki: hex::encode(root.mldsa65_spki()),
            p384_fingerprint: p384.canton_fingerprint(),
            mldsa65_fingerprint: mldsa65.canton_fingerprint(),
            namespace: root.namespace()?,
        })
    }

    /// The pair's public keys, P-384 first.
    pub fn public_keys(&self) -> Result<[PartyPublicKey; 2]> {
        Ok([
            spki(&self.p384_spki, PartyKeySpec::EcP384)?,
            spki(&self.mldsa65_spki, PartyKeySpec::MlDsa65)?,
        ])
    }
}

fn ensure_absent(path: &Path) -> Result<()> {
    ensure!(
        fs::symlink_metadata(path).is_err(),
        "{} exists and is never replaced",
        path.display()
    );
    Ok(())
}

#[expect(unsafe_code, reason = "one call of the C library, for a descriptor that is open")]
unsafe extern "C" {
    fn fsync(fd: c_int) -> c_int;
}

/// Written to the disk; on macOS with plain `fsync` where a file system lacks the full flush asked for
/// there. Elsewhere the first answer counts, since a write error is told only once.
#[expect(unsafe_code, reason = "one call of the C library, for a descriptor that is open")]
fn synced(file: &fs::File) -> std::io::Result<()> {
    match file.sync_all() {
        // SAFETY: the descriptor is open.
        Err(_) if cfg!(target_os = "macos") => match unsafe { fsync(file.as_raw_fd()) } {
            0 => Ok(()),
            _ => Err(std::io::Error::last_os_error()),
        },
        done => done,
    }
}

/// Writes `path` whole or not at all and never over an existing file: a synced file beside it, under
/// a name that begins with a dot, gets the name `path`.
fn write_new(path: &Path, bytes: &[u8]) -> Result<()> {
    write_new_linked_by(|from, to| fs::hard_link(from, to), path, bytes)
}

/// [`write_new`] with `link` to make the hard link. Where it refuses, as on FAT and ExFAT, the file is
/// renamed once nothing has its name.
fn write_new_linked_by(
    link: impl Fn(&Path, &Path) -> std::io::Result<()>,
    path: &Path,
    bytes: &[u8],
) -> Result<()> {
    let name = path.file_name().ok_or_else(|| anyhow!("{} names no file", path.display()))?;
    let dir = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let mut temp_name = std::ffi::OsString::from(".");
    temp_name.push(name);
    // Its own name each time: a stick pulled out while it is written keeps the file.
    temp_name.push(format!(".{}-{}.tmp", std::process::id(), agent_logic::clock::now_micros_i64()));
    let temp = dir.join(temp_name);
    let linked = (|| -> Result<bool> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o644)
            .open(&temp)
            .with_context(|| temp.display().to_string())?;
        file.write_all(bytes).and_then(|()| synced(&file)).with_context(|| temp.display().to_string())?;
        match link(&temp, path) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                Err(e).with_context(|| format!("{} (an existing file is never replaced)", path.display()))
            }
            Err(_) => {
                ensure_absent(path)?;
                fs::rename(&temp, path).with_context(|| path.display().to_string())?;
                Ok(false)
            }
        }
    })();
    let folder = || fs::File::open(dir).and_then(|folder| synced(&folder));
    if matches!(linked, Ok(false)) {
        // Such a file system need not sync a folder; the file is on the stick once it is ejected.
        let _ = folder();
        return Ok(());
    }
    let removed = fs::remove_file(&temp);
    linked?;
    removed.with_context(|| format!("{} was written, but its copy {} is left: delete it", path.display(), temp.display()))?;
    folder().with_context(|| format!("folder {}", dir.display()))
}

/// A plain file of at most `max` bytes.
fn read_bounded(path: &Path, max: u64, what: &str) -> Result<Vec<u8>> {
    let meta = fs::symlink_metadata(path).with_context(|| format!("{what} {}", path.display()))?;
    ensure!(meta.is_file(), "{what} {} is not a plain file", path.display());
    ensure!(meta.len() <= max, "{what} {} is larger than {max} bytes", path.display());
    let file = fs::File::open(path).with_context(|| format!("{what} {}", path.display()))?;
    let mut bytes = Vec::new();
    file.take(max.saturating_add(1))
        .read_to_end(&mut bytes)
        .with_context(|| format!("{what} {}", path.display()))?;
    ensure!(
        u64::try_from(bytes.len()).is_ok_and(|len| len <= max),
        "{what} {} is larger than {max} bytes",
        path.display()
    );
    Ok(bytes)
}

fn read_public(path: &Path) -> Result<RootPub> {
    serde_json::from_slice(&read_bounded(path, MAX_PUBLIC_FILE_BYTES, "public root file")?)
        .map_err(|e| anyhow!("{} is not a public root file: {e}", path.display()))
}

fn write_public(path: &Path, public: &RootPub, out: &mut dyn Write) -> Result<()> {
    let mut json = serde_json::to_vec_pretty(public)?;
    json.push(b'\n');
    write_new(path, &json)?;
    writeln!(out, "Wrote {}", path.display())?;
    Ok(())
}

fn describe_root(public: &RootPub, out: &mut dyn Write) -> Result<()> {
    writeln!(out, "P-384 root:     {}", public.p384_fingerprint)?;
    writeln!(out, "ML-DSA-65 root: {}", public.mldsa65_fingerprint)?;
    writeln!(out, "Namespace:      {}", public.namespace)?;
    Ok(())
}

/// The namespace a root pair owns together.
fn namespace_of(keys: &[PartyPublicKey; 2]) -> Result<String> {
    let [p384, mldsa65] = keys;
    message_signing::compute_decentralized_namespace(&[&p384.canton_fingerprint(), &mldsa65.canton_fingerprint()])
}

/// The name of a root key's entry in the password manager, from the party's name and the key's public
/// halves alone.
fn entry_name(party: &str, keys: &[PartyPublicKey; 2]) -> Result<String> {
    let namespace = namespace_of(keys)?;
    let start = namespace.get(..12).ok_or_else(|| anyhow!("a namespace of less than 12 characters"))?;
    Ok(format!("{party} root key {start}"))
}

/// Whether the party's id carries the namespace of the root pair `keys`.
fn founding(party: &PartyId, keys: &[PartyPublicKey; 2]) -> Result<&'static str> {
    Ok(if namespace_of(keys)? == party.namespace() {
        "this root key founded the party"
    } else {
        "the party's roots were rotated since, or this is another party's key"
    })
}

/// One line typed or pasted after `prompt` without being shown.
async fn hidden(prompt: &str, prompter: &dyn Prompter, out: &mut (dyn Write + Send)) -> Result<Zeroizing<String>> {
    prompter
        .secret_line(prompt, out, PROMPT_TIMEOUT)
        .await?
        .ok_or_else(|| anyhow!("nothing was entered within {PROMPT_TIMEOUT:?}"))
}

/// A pasted key, once it is whole and of the public keys `wanted`, if these are known.
fn pasted_root(line: &str, wanted: Option<&[PartyPublicKey; 2]>) -> Result<RootSeed> {
    let root = RootSeed::open(&*root_seed::record_from_hex(line)?)?;
    ensure!(wanted.is_none_or(|wanted| root.public_keys() == *wanted), "this is another root key");
    Ok(root)
}

/// The key of `entry`, pasted hidden; only one of the public keys `wanted` is taken, if these are known.
async fn paste_root(
    entry: &str,
    wanted: Option<&[PartyPublicKey; 2]>,
    prompter: &dyn Prompter,
    clipboard: &dyn Clipboard,
    out: &mut (dyn Write + Send),
) -> Result<RootSeed> {
    let prompt = format!("Paste {entry} from the password manager (hidden): ");
    let _emptied = Emptied(clipboard);
    for _ in 0..KEY_TRIES {
        match pasted_root(&hidden(&prompt, prompter, out).await?, wanted) {
            Ok(root) => return Ok(root),
            Err(e) => writeln!(out, "Not taken: {e}.")?,
        }
    }
    bail!("the root key was not pasted in {KEY_TRIES} tries")
}

/// Has a new key saved in the password manager: copied, then pasted back from there once the
/// clipboard is empty again.
async fn save_root(
    record: &[u8; SEED_RECORD_LEN],
    party: &str,
    wanted: &[PartyPublicKey; 2],
    prompter: &dyn Prompter,
    clipboard: &dyn Clipboard,
    out: &mut (dyn Write + Send),
) -> Result<()> {
    let entry = entry_name(party, wanted)?;
    writeln!(out, "This is a new root key of {party}. Its entry in the password manager is to be named:\n  {entry}")?;
    let _emptied = Emptied(clipboard);
    let mut refused = 0usize;
    loop {
        writeln!(out, "The key goes to the clipboard next. Are you ready to save it in the password manager?")?;
        confirm_typed(prompter, out, "yes", Yes::Refused).await?;
        let shown = copy_root(record, clipboard)?;
        let saved = format!("Copied: {shown}. Save it as '{entry}', then press Return: ");
        hidden(&saved, prompter, out).await?;
        clipboard.put("")?;
        writeln!(out, "The clipboard is empty again.")?;
        let prompt = format!("Paste '{entry}' back from the password manager (hidden), or type '{AGAIN}' to copy it once more: ");
        loop {
            let line = hidden(&prompt, prompter, out).await?;
            if line.trim() == AGAIN {
                break;
            }
            match pasted_root(&line, Some(wanted)) {
                Ok(_) => return Ok(()),
                Err(e) => writeln!(out, "Not taken: {e}.")?,
            }
            refused = refused.saturating_add(1);
            ensure!(refused < KEY_TRIES, "the root key was not pasted back in {KEY_TRIES} tries");
        }
    }
}

/// Puts a key on the clipboard; returns its first and last 2 characters, all that is shown of it.
fn copy_root(record: &[u8; SEED_RECORD_LEN], clipboard: &dyn Clipboard) -> Result<String> {
    let text = root_seed::record_to_hex(record);
    clipboard.put(&text)?;
    let last = text.len().saturating_sub(2);
    Ok(format!("{}...{}", text.get(..2).unwrap_or_default(), text.get(last..).unwrap_or_default()))
}

/// Refuses before a key is made: without a person at a terminal, or for what cannot name a party.
fn ensure_can_make_root(party: &str, prompter: &dyn Prompter) -> Result<()> {
    ensure!(prompter.interactive(), NO_TERMINAL);
    // A whole id of any namespace, so that the name is checked by the rule for party ids.
    ensure!(
        PartyId::parse(&format!("{party}::1220{}", "0".repeat(64))).is_ok(),
        "a party's name is the part of its id before '::': letters, digits, '-' and '_'"
    );
    Ok(())
}

/// A new root key of the party named `party`; only its public file `path` is written, once the key is
/// saved in the password manager.
async fn make_root(
    path: &Path,
    party: &str,
    prompter: &dyn Prompter,
    clipboard: &dyn Clipboard,
    out: &mut (dyn Write + Send),
) -> Result<(RootSeed, RootPub)> {
    ensure_absent(path)?;
    let record = root_seed::generate_record()?;
    let root = RootSeed::open(&record)?;
    let keys = root.public_keys();
    save_root(&record, party, &keys, prompter, clipboard, out).await.context(VOID_KEY)?;
    let (public, entry) = (RootPub::of(&root)?, entry_name(party, &keys)?);
    write_public(path, &public, out).with_context(|| {
        format!(
            "the key is saved as '{entry}' and is good; if its public file is missing, \
             'cloud-agent airgap root-pub --dir <folder>' writes it as {ROOT_PUB_FILE}"
        )
    })?;
    describe_root(&public, out)?;
    Ok((root, public))
}

/// Makes the root key of the party named `party`, or its next one with `next`, and writes only its
/// public file into `dir`, once the key is saved in the password manager.
pub async fn init_root(
    dir: &Path,
    party: &str,
    next: bool,
    prompter: &dyn Prompter,
    clipboard: &dyn Clipboard,
    out: &mut (dyn Write + Send),
) -> Result<RootPub> {
    ensure_can_make_root(party, prompter)?;
    fs::create_dir_all(dir).with_context(|| format!("folder {}", dir.display()))?;
    let path = dir.join(if next { NEXT_ROOT_PUB_FILE } else { ROOT_PUB_FILE });
    make_root(&path, party, prompter, clipboard, out).await.map(|(_, public)| public)
}

fn fingerprints(p384_spki: &str, mldsa65_spki: &str) -> Result<String> {
    let p384 = spki(p384_spki, PartyKeySpec::EcP384)?;
    let mldsa65 = spki(mldsa65_spki, PartyKeySpec::MlDsa65)?;
    Ok(format!("{} + {}", p384.canton_fingerprint(), mldsa65.canton_fingerprint()))
}

fn permission(code: i32) -> &'static str {
    match code {
        1 => "submits",
        2 => "confirms",
        3 => "observes",
        _ => "unknown permission",
    }
}

fn subject(subject: CeremonySubject) -> &'static str {
    match subject {
        CeremonySubject::TopologyHash => "topology hash",
        CeremonySubject::OpCert => "op-cert",
        CeremonySubject::RootLink => "root link",
        CeremonySubject::ControlEntry => "control entry",
        CeremonySubject::OwnerKeys => "owner keys",
    }
}

/// What is typed to confirm: a genesis names its owner account, an owner_keys ceremony its
/// statement's number, any other ceremony the namespace's or the hosting's next serial.
fn confirmation_phrase(request: &CeremonyRequest) -> Result<String> {
    if request.kind == CeremonyKind::Genesis {
        let entry = decoded_entry(request)?.ok_or_else(|| anyhow!("genesis carries its entry"))?;
        let EntryBody::Link(link) = entry.body() else {
            bail!("a genesis entry links an owner");
        };
        return Ok(format!("sign owner {}", link.owner_account.get()));
    }
    if let Some(statement) = ceremony::owner_keys_of(request)? {
        return Ok(format!("sign owner keys {}", statement.number));
    }
    Ok(format!("sign serial {}", request.new_dnd_serial.or(request.new_ptp_serial).unwrap_or(1)))
}

/// `text` with every character unsafe on a terminal replaced.
fn shown(text: &str) -> String {
    text.chars().map(|c| if signing_gate::text::is_log_unsafe(c) { '?' } else { c }).collect()
}

fn hosts_text(hosting: &Hosting) -> String {
    let hosts: Vec<String> = hosting
        .hosts
        .iter()
        .map(|host| {
            let onboarding = if host.onboarding { ", onboarding" } else { "" };
            format!("{} ({}{onboarding})", shown(&host.participant_uid), permission(host.permission))
        })
        .collect();
    let listed = if hosts.is_empty() { "none".to_owned() } else { hosts.join(", ") };
    format!("{listed}; threshold {}", hosting.confirmation_threshold)
}

fn utc(time: UtcTime) -> String {
    u64::try_from(time.unix_secs()).map_or_else(|_| "before 1970".to_owned(), ceremony::utc_text)
}

fn decoded_entry(request: &CeremonyRequest) -> Result<Option<LogEntry>> {
    ceremony::entry_bytes(request)?
        .map(|bytes| {
            LogEntry::decode(&bytes).map_err(|e| anyhow!("the request's control entry does not decode: {}", e.code_name()))
        })
        .transpose()
}

/// What the carried control entry says: for a link its owner, controllers and end, for a key
/// rotation the new agent key and serial.
fn describe_entry(request: &CeremonyRequest, out: &mut dyn Write) -> Result<()> {
    let Some(entry) = decoded_entry(request)? else {
        return Ok(());
    };
    let body = entry.body();
    writeln!(
        out,
        "  entry:       {} #{}, made {}, effective {}",
        body.kind().as_str(),
        entry.seq(),
        utc(entry.created_at()),
        utc(entry.effective_at())
    )?;
    match body {
        EntryBody::Link(link) => {
            writeln!(out, "  owner:       account {}", link.owner_account.get())?;
            writeln!(out, "  link ends:   {}", utc(link.expires_at))?;
            for controller in &link.controllers {
                writeln!(
                    out,
                    "  controller:  {} ({}), {} key {}, may {}",
                    controller.label().as_str(),
                    controller.id().fingerprint(),
                    controller.controller_type().as_str(),
                    short_hash(controller.key().key_bytes()),
                    controller.capabilities()
                )?;
            }
        }
        EntryBody::RotateAgentKey(rotation) => writeln!(
            out,
            "  new agent:   key {} at serial {}",
            short_hash(rotation.new_agent_key.as_bytes()),
            rotation.topology_serial
        )?,
        _ => {}
    }
    Ok(())
}

/// The first 8 bytes of SHA-256, in hex.
fn short_hash(bytes: &[u8]) -> String {
    use sha2::Digest as _;
    hex::encode(sha2::Sha256::digest(bytes).get(..8).unwrap_or_default())
}

fn summarize(request: &CeremonyRequest, sha256: &str, signables: &[Signable], out: &mut dyn Write) -> Result<()> {
    let keys = &request.keys;
    let party = PartyId::parse(&request.party_id).map_err(|_| anyhow!("the request names no party"))?;
    writeln!(out, "Ceremony request {sha256}")?;
    writeln!(out, "  kind:        {}", request.kind.as_str())?;
    match ceremony::recovery_stage(request) {
        Some(RecoveryStage::OpCert) => writeln!(
            out,
            "  recovery:    new op keys at hosting serial {}; the current op keys take no part",
            request.new_ptp_serial.unwrap_or(request.ptp_serial)
        )?,
        Some(RecoveryStage::Change) => writeln!(
            out,
            "  recovery:    the change to the new op keys their op-cert names; the current op keys take no part"
        )?,
        None => {}
    }
    writeln!(out, "  network:     {}", request.network)?;
    writeln!(out, "  party:       {party}")?;
    writeln!(
        out,
        "  serials:     namespace {} -> {}, hosting {} -> {}",
        request.dnd_serial,
        request.new_dnd_serial.unwrap_or(request.dnd_serial),
        request.ptp_serial,
        request.new_ptp_serial.unwrap_or(request.ptp_serial)
    )?;
    writeln!(out, "  roots:       {}", fingerprints(&keys.root.p384_spki, &keys.root.mldsa65_spki)?)?;
    writeln!(out, "  founding:    {}", founding(&party, &keys.root.public_keys()?)?)?;
    if let Some(new_root) = &keys.new_root {
        writeln!(out, "  new roots:   {}", fingerprints(&new_root.p384_spki, &new_root.mldsa65_spki)?)?;
    }
    writeln!(out, "  op keys:     {}", fingerprints(&keys.op_p384_spki, &keys.op_mldsa65_spki)?)?;
    if let (Some(p384), Some(mldsa65)) = (&keys.new_op_p384_spki, &keys.new_op_mldsa65_spki) {
        writeln!(out, "  new op keys: {}", fingerprints(p384, mldsa65)?)?;
    }
    match &request.hosting_before {
        Some(before) => {
            writeln!(out, "  hosts now:   {}", hosts_text(before))?;
            writeln!(out, "  hosts after: {}", hosts_text(&request.hosting))?;
        }
        None if ceremony::recovery_stage(request) == Some(RecoveryStage::OpCert) => {
            writeln!(out, "  hosts:       not in this request; the next one, for the change itself, names them")?
        }
        None if matches!(request.kind, CeremonyKind::Genesis | CeremonyKind::RootRotation | CeremonyKind::OwnerKeys) => writeln!(
            out,
            "  hosts:       {} (as the request names them; no transaction here lists them)",
            hosts_text(&request.hosting)
        )?,
        None => writeln!(out, "  hosts:       {}", hosts_text(&request.hosting))?,
    }
    for signable in signables {
        writeln!(out, "  signs:       {} {}", subject(signable.subject), signable.covers)?;
    }
    describe_owner_keys(request, out)?;
    describe_entry(request, out)
}

/// The number of a statement of the owner's keys, and each key in 8 groups of 8 digits.
fn describe_owner_keys(request: &CeremonyRequest, out: &mut dyn Write) -> Result<()> {
    let Some(statement) = ceremony::owner_keys_of(request)? else {
        return Ok(());
    };
    writeln!(
        out,
        "  owner keys:  number {}; from then on only these keys order payments for the party",
        statement.number
    )?;
    for key in &statement.keys {
        writeln!(out, "    {}", groups_of_8(&hex::encode(key)))?;
    }
    writeln!(out, "  Compare every key, all 64 digits, with what its owner's own machine shows.")?;
    Ok(())
}

fn groups_of_8(digits: &str) -> String {
    let mut out = String::with_capacity(digits.len().saturating_add(8));
    for (at, digit) in digits.chars().enumerate() {
        if at > 0 && at.checked_rem(8) == Some(0) {
            out.push(' ');
        }
        out.push(digit);
    }
    out
}

/// When the request's control entry must reach the rpc. This machine's clock may be off, so a
/// time too late only warns.
fn write_entry_due(request: &CeremonyRequest, now_unix: u64, out: &mut dyn Write) -> Result<()> {
    let Some(deadline) = ceremony::entry_deadline(request)? else {
        return Ok(());
    };
    writeln!(out, "  entry due:   at the rpc by {}", ceremony::utc_text(deadline))?;
    if now_unix.saturating_add(ceremony::ENTRY_UPLOAD_MARGIN_SECS) > deadline {
        writeln!(
            out,
            "Warning: by this machine's clock ({}) the entry has less than {} minutes left, and the rpc \
             refuses it once it is late. Unless this clock is wrong, order the ceremony again instead.",
            ceremony::utc_text(now_unix),
            ceremony::ENTRY_UPLOAD_MARGIN_SECS.checked_div(60).unwrap_or_default()
        )?;
    }
    Ok(())
}

/// Both signatures checked again by a second implementation before they leave the machine.
fn cross_check(root: &RootSeed, message: &[u8], p384_der: &[u8], mldsa65: &[u8]) -> Result<()> {
    use aws_lc_rs::signature::{ECDSA_P384_SHA384_ASN1, ML_DSA_65, UnparsedPublicKey};
    UnparsedPublicKey::new(&ECDSA_P384_SHA384_ASN1, root.p384_spki().as_slice())
        .verify(message, p384_der)
        .map_err(|_| anyhow!("the second check refused a P-384 signature"))?;
    UnparsedPublicKey::new(&ML_DSA_65, root.mldsa65_spki().as_slice())
        .verify(message, mldsa65)
        .map_err(|_| anyhow!("the second check refused an ML-DSA-65 signature"))
}

/// A ceremony request whose checks passed.
struct Checked {
    json: Vec<u8>,
    request: CeremonyRequest,
    party: PartyId,
    roots: [PartyPublicKey; 2],
    signables: Vec<Signable>,
}

impl Checked {
    fn read(path: &Path) -> Result<Self> {
        Self::of(Self::bytes(path)?)
    }

    /// The bytes of a request's file, unless it is too large for one.
    fn bytes(path: &Path) -> Result<Vec<u8>> {
        read_bounded(path, u64::try_from(MAX_CEREMONY_JSON_BYTES).unwrap_or(u64::MAX), "request")
    }

    fn of(json: Vec<u8>) -> Result<Self> {
        let request = CeremonyRequest::from_json(&json)?;
        ceremony::verify_request(&request)?;
        Ok(Self {
            party: PartyId::parse(&request.party_id).map_err(|_| anyhow!("the request names no party"))?,
            roots: request.keys.root.public_keys()?,
            signables: ceremony::signables(&request)?,
            json,
            request,
        })
    }

    /// Shows what the request changes.
    fn show(&self, out: &mut dyn Write) -> Result<()> {
        summarize(&self.request, &document_sha256(&self.json), &self.signables, out)?;
        let now = agent_logic::clock::unix_now().map_or(0, |since| since.as_secs());
        write_entry_due(&self.request, now, out)
    }

    async fn confirm(&self, prompter: &dyn Prompter, out: &mut (dyn Write + Send)) -> Result<()> {
        confirm_typed(prompter, out, &confirmation_phrase(&self.request)?, Yes::Refused).await
    }

    /// Signs everything the request's kind needs with its roots, and with its new ones if it names
    /// any; writes the response and returns its SHA-256.
    fn sign(&self, root: &RootSeed, next: Option<&RootSeed>, path: &Path, out: &mut dyn Write) -> Result<String> {
        let mut signatures = Vec::new();
        for signable in &self.signables {
            for slot in ceremony::required_signers(self.request.kind, signable.subject) {
                let key = match slot {
                    RootSlot::Current => root,
                    RootSlot::Pending => next.ok_or_else(|| anyhow!("no new roots to sign with"))?,
                };
                let (p384_der, mldsa65) = key.sign(&signable.message)?;
                cross_check(key, &signable.message, &p384_der, &mldsa65)?;
                signatures.push(CeremonySignature {
                    subject: signable.subject,
                    signer: *slot,
                    covers: signable.covers.clone(),
                    p384_der_b64: STANDARD.encode(&p384_der),
                    mldsa65_b64: STANDARD.encode(&mldsa65),
                });
            }
        }
        let response = CeremonyResponse {
            schema: CEREMONY_SCHEMA.into(),
            request_sha256: document_sha256(&self.json),
            signatures,
        };
        ceremony::check_response(&self.json, &response)?;
        let mut json = serde_json::to_vec_pretty(&response)?;
        json.push(b'\n');
        write_new(path, &json)?;
        let response_sha256 = document_sha256(&json);
        writeln!(out, "Wrote {} ({} signatures)", path.display(), response.signatures.len())?;
        writeln!(out, "Response SHA-256: {response_sha256}")?;
        Ok(response_sha256)
    }
}

/// Checks a request, shows its summary, and once its phrase is typed and its root keys are pasted
/// signs everything its kind needs; writes the response and returns its SHA-256.
pub async fn sign(
    request: &Path,
    response_path: &Path,
    prompter: &dyn Prompter,
    clipboard: &dyn Clipboard,
    out: &mut (dyn Write + Send),
) -> Result<String> {
    // Before any check: the key may be on the clipboard already.
    let _emptied = Emptied(clipboard);
    ensure_absent(response_path)?;
    let checked = Checked::read(request)?;
    checked.show(out)?;
    checked.confirm(prompter, out).await?;
    let entry = |keys| anyhow::Ok(format!("'{}'", entry_name(checked.party.hint(), keys)?));
    let root = paste_root(&entry(&checked.roots)?, Some(&checked.roots), prompter, clipboard, out).await?;
    let next = match &checked.request.keys.new_root {
        Some(keys) => {
            let keys = keys.public_keys()?;
            Some(paste_root(&entry(&keys)?, Some(&keys), prompter, clipboard, out).await?)
        }
        None => None,
    };
    checked.sign(&root, next.as_ref(), response_path, out)
}

/// Checks a bundle's chain from the party's namespace to the roots that signed its op-cert; with
/// `root_pub`, those roots must be that file's.
pub fn verify_bundle(bundle: &Path, root_pub: Option<&Path>, out: &mut dyn Write) -> Result<()> {
    let bytes = read_bounded(bundle, MAX_PUBLIC_FILE_BYTES, "bundle")?;
    let parsed: OpCertBundle =
        serde_json::from_slice(&bytes).map_err(|e| anyhow!("{} is not an op-cert bundle: {e}", bundle.display()))?;
    let (_, canonical, signature, links) = parsed.to_parsed()?;
    let link_count = links.len();
    let cert = PartyRecord::verify_op_cert_chain(canonical, signature, links)?;
    let roots = [cert.root_p384_public_key.clone(), cert.root_mldsa65_public_key.clone()];
    writeln!(out, "Op-cert of {} on {}", cert.party_id, cert.network)?;
    writeln!(out, "  serials:    namespace {}, hosting {}", cert.dnd_serial, cert.ptp_serial)?;
    writeln!(
        out,
        "  roots:      {} + {}",
        cert.root_p384_public_key.canton_fingerprint(),
        cert.root_mldsa65_public_key.canton_fingerprint()
    )?;
    writeln!(
        out,
        "  op keys:    {} + {}",
        cert.op_p384_public_key.canton_fingerprint(),
        cert.op_mldsa65_public_key.canton_fingerprint()
    )?;
    writeln!(out, "  root links: {link_count}")?;
    writeln!(out, "  issued at:  {}", cert.issued_at)?;
    writeln!(out, "The chain from the party's namespace to these roots verifies.")?;
    if let Some(path) = root_pub {
        ensure!(
            read_public(path)?.public_keys()? == roots,
            "the op-cert is signed by other roots than {}",
            path.display()
        );
        writeln!(out, "The roots are those of {}.", path.display())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
