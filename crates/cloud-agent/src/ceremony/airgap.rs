//! The offline side of a root ceremony: a root folder, signing a request, checking an op-cert bundle.

use std::fs;
use std::io::{Read as _, Write};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

use agent_control::{EntryBody, LogEntry, UtcTime};
use agent_logic::secret::Zeroizing;
use agent_logic::signer::root_seed::{self, RootSeed, SEED_RECORD_LEN, SHEET_LINES};
use agent_logic::signer::session::OpCertBundle;
use anyhow::{Context as _, Result, anyhow, bail, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use clap::Subcommand;
use message_signing::{PartyKeySpec, PartyPublicKey};
use serde::{Deserialize, Serialize};
use signing_gate::ceremony::{self, RecoveryStage, Signable};
use signing_gate::request::MAX_CEREMONY_JSON_BYTES;
use signing_gate::record::{
    CEREMONY_SCHEMA, CeremonyKind, CeremonyRequest, CeremonyResponse, CeremonySignature, CeremonySubject, Hosting,
    PartyRecord, RootKeys, RootSlot, document_sha256, spki,
};

use crate::control::prompt::{PROMPT_TIMEOUT, Prompter, Terminal, Yes, confirm_typed};

/// Files of a root folder.
pub const ROOT_FILE: &str = "root.sr01";
pub const NEXT_ROOT_FILE: &str = "next-root.sr01";
pub const ROOT_PUB_FILE: &str = "root-pub.json";
pub const NEXT_ROOT_PUB_FILE: &str = "next-root-pub.json";

const MAX_SEED_FILE_BYTES: u64 = 1024;
const MAX_PUBLIC_FILE_BYTES: u64 = 1 << 20;
const SHEET_LINE_TRIES: usize = 3;

/// Subcommands under `cloud-agent airgap`; they never use the network.
#[derive(Subcommand, Debug, Clone)]
pub enum AirgapCommands {
    /// Make a root pair in a private folder and show its paper sheet once
    InitRoot {
        /// Root folder, made with mode 0700; its files are never replaced
        #[arg(long, default_value = "roots")]
        dir: PathBuf,
        /// Make the pair a root rotation moves to (next-root.sr01) instead of root.sr01
        #[arg(long)]
        next: bool,
        /// Restore the pair by typing its paper sheet instead of making a new one
        #[arg(long)]
        from_sheet: bool,
    },
    /// Check a ceremony request, show what it changes, and sign it once `sign serial <N>` is typed
    /// (for a genesis `sign owner <account>`, for the owner's keys `sign owner keys <number>`)
    Sign {
        /// The request file
        #[arg(long = "in", value_name = "FILE")]
        input: PathBuf,
        /// Seed file of the current roots
        #[arg(long, value_name = "FILE")]
        root: PathBuf,
        /// Seed file of the new roots, for a root rotation
        #[arg(long, value_name = "FILE")]
        next_root: Option<PathBuf>,
        /// The response file to write; an existing file is never replaced
        #[arg(long, value_name = "FILE")]
        out: PathBuf,
    },
    /// Show a seed file's paper sheet again once `print sheet` is typed
    PrintSheet {
        /// The seed file
        #[arg(long, value_name = "FILE")]
        root: PathBuf,
    },
    /// Check an op-cert bundle's chain from the party's namespace to the roots that signed it
    VerifyBundle {
        /// The bundle (op-cert.json)
        #[arg(long, value_name = "FILE")]
        bundle: PathBuf,
        /// A root folder's public file: the bundle must be signed by those roots
        #[arg(long, value_name = "FILE")]
        root_pub: Option<PathBuf>,
    },
}

/// Runs an airgap command on this terminal.
pub async fn run(command: AirgapCommands) -> Result<()> {
    let mut out = std::io::stdout();
    match command {
        AirgapCommands::InitRoot { dir, next, from_sheet } => {
            init_root(&dir, next, from_sheet, &Terminal, &mut out).await.map(|_| ())
        }
        AirgapCommands::Sign { input, root, next_root, out: response } => {
            let files = SignFiles {
                request: &input,
                root: &root,
                next_root: next_root.as_deref(),
                response: &response,
            };
            sign(&files, &Terminal, &mut out).await.map(|_| ())
        }
        AirgapCommands::PrintSheet { root } => print_sheet(&root, &Terminal, &mut out).await,
        AirgapCommands::VerifyBundle { bundle, root_pub } => verify_bundle(&bundle, root_pub.as_deref(), &mut out),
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

fn private(mode: u32) -> bool {
    mode & 0o077 == 0
}

fn private_folder(dir: &Path) -> Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .with_context(|| format!("root folder {}", dir.display()))?;
    let meta = fs::symlink_metadata(dir).with_context(|| format!("root folder {}", dir.display()))?;
    ensure!(meta.is_dir(), "{} is not a folder", dir.display());
    ensure!(private(meta.permissions().mode()), "root folder {} is open to group or others", dir.display());
    Ok(())
}

fn ensure_absent(path: &Path) -> Result<()> {
    ensure!(
        fs::symlink_metadata(path).is_err(),
        "{} exists and is never replaced",
        path.display()
    );
    Ok(())
}

/// Writes `path` whole or not at all: a synced file beside it, linked in place so that an existing
/// file is never replaced, then the folder synced.
fn write_new(path: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    let name = path.file_name().ok_or_else(|| anyhow!("{} names no file", path.display()))?;
    let dir = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let mut temp_name = std::ffi::OsString::from(".");
    temp_name.push(name);
    temp_name.push(format!(".{}.tmp", std::process::id()));
    let temp = dir.join(temp_name);
    let linked = (|| -> Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&temp)
            .with_context(|| format!("{} (an existing file is never replaced)", temp.display()))?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::hard_link(&temp, path).with_context(|| format!("{} (an existing file is never replaced)", path.display()))
    })();
    let removed = fs::remove_file(&temp);
    linked?;
    removed.with_context(|| format!("{} was written, but its copy {} is left: delete it", path.display(), temp.display()))?;
    fs::File::open(dir)
        .and_then(|folder| folder.sync_all())
        .with_context(|| format!("folder {}", dir.display()))
}

/// A plain file of at most `max` bytes.
fn read_bounded(path: &Path, max: u64, what: &str) -> Result<Zeroizing<Vec<u8>>> {
    let meta = fs::symlink_metadata(path).with_context(|| format!("{what} {}", path.display()))?;
    ensure!(meta.is_file(), "{what} {} is not a plain file", path.display());
    ensure!(meta.len() <= max, "{what} {} is larger than {max} bytes", path.display());
    let file = fs::File::open(path).with_context(|| format!("{what} {}", path.display()))?;
    // Sized once from the file, so that no copy of a seed is left behind by a growing buffer.
    let mut bytes = Zeroizing::new(Vec::with_capacity(
        usize::try_from(meta.len().min(max).saturating_add(1)).unwrap_or_default(),
    ));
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

fn read_record(path: &Path) -> Result<Zeroizing<[u8; SEED_RECORD_LEN]>> {
    let bytes = read_bounded(path, MAX_SEED_FILE_BYTES, "seed file")?;
    let meta = fs::symlink_metadata(path)?;
    ensure!(private(meta.permissions().mode()), "seed file {} is open to group or others", path.display());
    let text = std::str::from_utf8(&bytes).map_err(|_| anyhow!("seed file {} is not text", path.display()))?;
    root_seed::record_from_hex(text).with_context(|| format!("seed file {}", path.display()))
}

fn read_root(path: &Path) -> Result<RootSeed> {
    let record = read_record(path)?;
    RootSeed::open(&record).with_context(|| format!("seed file {}", path.display()))
}

fn write_sheet(record: &[u8; SEED_RECORD_LEN], out: &mut dyn Write) -> Result<()> {
    for line in root_seed::sheet_lines(record) {
        writeln!(out, "{}", line.as_str())?;
    }
    Ok(())
}

fn describe_root(public: &RootPub, out: &mut dyn Write) -> Result<()> {
    writeln!(out, "P-384 root:     {}", public.p384_fingerprint)?;
    writeln!(out, "ML-DSA-65 root: {}", public.mldsa65_fingerprint)?;
    writeln!(out, "Namespace:      {}", public.namespace)?;
    Ok(())
}

/// The sheet typed back line by line; a mistyped line is asked for again.
async fn type_sheet(prompter: &dyn Prompter, out: &mut dyn Write) -> Result<Zeroizing<[u8; SEED_RECORD_LEN]>> {
    ensure!(prompter.interactive(), "no terminal to type the sheet on");
    writeln!(out, "Type the {SHEET_LINES} lines of the sheet as written, number and check included.")?;
    let mut sheet = root_seed::SheetRecord::default();
    for n in 1..=SHEET_LINES {
        let mut accepted = false;
        for _ in 0..SHEET_LINE_TRIES {
            write!(out, "line {n:02}: ")?;
            out.flush()?;
            let line = prompter
                .secret_line(PROMPT_TIMEOUT)
                .await?
                .ok_or_else(|| anyhow!("no line typed within {PROMPT_TIMEOUT:?}"))?;
            match root_seed::sheet_line(&line) {
                Ok(Some((typed, bytes))) if usize::from(typed) == n => {
                    sheet.put(typed, &bytes)?;
                    accepted = true;
                    break;
                }
                Ok(Some((typed, _))) => writeln!(out, "That is line {typed}; type line {n}.")?,
                Ok(None) => writeln!(out, "Type line {n}.")?,
                Err(e) => writeln!(out, "{e}; type it again.")?,
            }
        }
        ensure!(accepted, "line {n} was not typed correctly in {SHEET_LINE_TRIES} tries");
    }
    sheet.finish()
}

/// Makes a root pair in `dir`, or the next pair with `next`; `from_sheet` restores the pair from
/// its paper sheet. Writes the seed file (0600) and the public file, never replacing either.
pub async fn init_root(
    dir: &Path,
    next: bool,
    from_sheet: bool,
    prompter: &dyn Prompter,
    out: &mut dyn Write,
) -> Result<RootPub> {
    let (seed_name, pub_name) = if next {
        (NEXT_ROOT_FILE, NEXT_ROOT_PUB_FILE)
    } else {
        (ROOT_FILE, ROOT_PUB_FILE)
    };
    private_folder(dir)?;
    let seed_path = dir.join(seed_name);
    let pub_path = dir.join(pub_name);
    ensure_absent(&seed_path)?;
    ensure_absent(&pub_path)?;
    let record = if from_sheet {
        type_sheet(prompter, out).await?
    } else {
        root_seed::generate_record()?
    };
    let public = RootPub::of(&RootSeed::open(&record)?)?;
    let mut seed_text = root_seed::record_to_hex(&record);
    seed_text.push('\n');
    write_new(&seed_path, seed_text.as_bytes(), 0o600)?;
    let mut json = serde_json::to_vec_pretty(&public)?;
    json.push(b'\n');
    write_new(&pub_path, &json, 0o644)?;
    writeln!(out, "Wrote {} and {}", seed_path.display(), pub_path.display())?;
    if !from_sheet {
        writeln!(out, "Write these {SHEET_LINES} lines on paper; the sheet restores the pair:")?;
        write_sheet(&record, out)?;
    }
    describe_root(&public, out)?;
    Ok(public)
}

/// Shows a seed file's sheet once `print sheet` is typed.
pub async fn print_sheet(root: &Path, prompter: &dyn Prompter, out: &mut dyn Write) -> Result<()> {
    let record = read_record(root)?;
    describe_root(&RootPub::of(&RootSeed::open(&record)?)?, out)?;
    confirm_typed(prompter, out, "print sheet", Yes::Refused).await?;
    writeln!(out)?;
    write_sheet(&record, out)
}

/// The files of one signing.
pub struct SignFiles<'a> {
    pub request: &'a Path,
    pub root: &'a Path,
    pub next_root: Option<&'a Path>,
    pub response: &'a Path,
}

fn holds(root: &RootSeed, keys: &RootKeys) -> bool {
    hex::encode(root.p384_spki()).eq_ignore_ascii_case(&keys.p384_spki)
        && hex::encode(root.mldsa65_spki()).eq_ignore_ascii_case(&keys.mldsa65_spki)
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
    writeln!(out, "  party:       {}", request.party_id)?;
    writeln!(
        out,
        "  serials:     namespace {} -> {}, hosting {} -> {}",
        request.dnd_serial,
        request.new_dnd_serial.unwrap_or(request.dnd_serial),
        request.ptp_serial,
        request.new_ptp_serial.unwrap_or(request.ptp_serial)
    )?;
    writeln!(out, "  roots:       {}", fingerprints(&keys.root.p384_spki, &keys.root.mldsa65_spki)?)?;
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

/// Checks a request, shows its summary, and once its phrase is typed signs everything its kind
/// needs; writes the response and returns its SHA-256.
pub async fn sign(files: &SignFiles<'_>, prompter: &dyn Prompter, out: &mut dyn Write) -> Result<String> {
    ensure_absent(files.response)?;
    let max = u64::try_from(MAX_CEREMONY_JSON_BYTES).unwrap_or(u64::MAX);
    let request_json = read_bounded(files.request, max, "request")?;
    let request = CeremonyRequest::from_json(&request_json)?;
    ceremony::verify_request(&request)?;
    let root = read_root(files.root)?;
    ensure!(
        holds(&root, &request.keys.root),
        "{} holds other roots than the request's",
        files.root.display()
    );
    let next = match (&request.keys.new_root, files.next_root) {
        (Some(keys), Some(path)) => {
            let next = read_root(path)?;
            ensure!(holds(&next, keys), "{} holds other roots than the request's new roots", path.display());
            Some(next)
        }
        (None, None) => None,
        (Some(_), None) => bail!("this request moves to new roots: pass --next-root"),
        (None, Some(_)) => bail!("this request keeps its roots: leave out --next-root"),
    };
    let request_sha256 = document_sha256(&request_json);
    let signables = ceremony::signables(&request)?;
    summarize(&request, &request_sha256, &signables, out)?;
    let now = agent_logic::clock::unix_now().map_or(0, |since| since.as_secs());
    write_entry_due(&request, now, out)?;
    let phrase = confirmation_phrase(&request)?;
    confirm_typed(prompter, out, &phrase, Yes::Refused).await?;

    let mut signatures = Vec::new();
    for signable in &signables {
        for slot in ceremony::required_signers(request.kind, signable.subject) {
            let key = match slot {
                RootSlot::Current => &root,
                RootSlot::Pending => next.as_ref().ok_or_else(|| anyhow!("no new roots to sign with"))?,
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
        request_sha256,
        signatures,
    };
    ceremony::check_response(&request_json, &response)?;
    let mut json = serde_json::to_vec_pretty(&response)?;
    json.push(b'\n');
    write_new(files.response, &json, 0o644)?;
    let response_sha256 = document_sha256(&json);
    writeln!(out, "Wrote {} ({} signatures)", files.response.display(), response.signatures.len())?;
    writeln!(out, "Response SHA-256: {response_sha256}")?;
    Ok(response_sha256)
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
        let public: RootPub = serde_json::from_slice(&read_bounded(path, MAX_PUBLIC_FILE_BYTES, "public root file")?)
            .map_err(|e| anyhow!("{} is not a public root file: {e}", path.display()))?;
        ensure!(
            public.public_keys()? == roots,
            "the op-cert is signed by other roots than {}",
            path.display()
        );
        writeln!(out, "The roots are those of {}.", path.display())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
