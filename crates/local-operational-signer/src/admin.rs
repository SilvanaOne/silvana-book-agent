//! What the reference signer's operator runs on its files: a new party's record, its hosting and
//! order, a ceremony's answer and close, and an agent's config in the store.

use std::fs;
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};

use agent_store::{AgentConfig, RESERVED_ENV, Version, check_config, parse_env_text};
use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::Deserialize;
use signing_gate::record::{
    CC_INSTRUMENT_ID, CeremonyKind, CeremonyResponse, CountCaps, Host, Hosting, Instrument, KeySlots, Market, OpKeys,
    PARTY_RECORD_SCHEMA, PartyRecord, PartyState, PlatformPins, PolicyMode, QuoteKey, QuoteLimits, RootKeys,
    document_sha256,
};

/// The control marker, which the store keeps apart from the config.
const MARKER_ENV: &str = "AGENT_CONTROL_HEAD";
/// The largest file the commands read.
const MAX_INPUT: u64 = 1024 * 1024;
/// How long an admin command waits for another to finish with the record folder.
const LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(10);
/// Tells the temporary files of one process apart.
static NEXT_TEMP: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// An exclusive lock on `dir`, held while a command reads, changes and writes what is in it.
fn folder_lock(dir: &Path) -> Result<fs::File> {
    let path = dir.join(".admin.lock");
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(&path)
        .with_context(|| format!("{}", path.display()))?;
    let deadline = std::time::Instant::now().checked_add(LOCK_WAIT).ok_or_else(|| anyhow!("time overflow"))?;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(fs::TryLockError::WouldBlock) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Err(fs::TryLockError::WouldBlock) => bail!("another admin command holds {}; try again", path.display()),
            Err(fs::TryLockError::Error(e)) => return Err(e).with_context(|| format!("lock {}", path.display())),
        }
    }
}

/// The lock on the folder of `path`.
fn lock_beside(path: &Path) -> Result<fs::File> {
    folder_lock(path.parent().ok_or_else(|| anyhow!("{} has no folder", path.display()))?)
}

/// The public half of a root pair, as `cloud-agent airgap init-root` writes it.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RootPub {
    pub p384_spki: String,
    pub mldsa65_spki: String,
    pub p384_fingerprint: String,
    pub mldsa65_fingerprint: String,
    pub namespace: String,
}

/// What a new record is made from.
#[derive(Debug)]
pub struct NewRecord<'a> {
    pub root_pub: &'a Path,
    pub hint: &'a str,
    pub lp: &'a str,
    pub network: &'a str,
    pub keys: &'a Path,
    pub op_p384: &'a str,
    pub op_mldsa65: &'a str,
    pub quote: &'a str,
    /// The server's values, `KEY=value` lines, as `cloud-agent ceremony server-config` writes them.
    pub server_env: &'a Path,
    /// `<id>,<base admin>,<base id>,<quote admin>,<quote id>` each.
    pub markets: &'a [String],
    /// Only log what the rules refuse; new records enforce them otherwise.
    pub observe: bool,
}

fn read_limited(path: &Path) -> Result<Vec<u8>> {
    let meta = fs::metadata(path).with_context(|| format!("{}", path.display()))?;
    ensure!(meta.is_file() && meta.len() <= MAX_INPUT, "{} is not a file of at most 1 MiB", path.display());
    fs::read(path).with_context(|| format!("{}", path.display()))
}

fn read_text(path: &Path) -> Result<String> {
    String::from_utf8(read_limited(path)?).map_err(|_| anyhow!("{} is not UTF-8", path.display()))
}

/// A record file, checked as the signer reads it.
pub fn read_record(path: &Path) -> Result<PartyRecord> {
    PartyRecord::from_json(&read_text(path)?).with_context(|| format!("record {}", path.display()))
}

/// Writes `bytes` to `path` through a private temporary file beside it, mode 0600; an existing
/// file is replaced only when `replace` is set. The caller holds the folder's lock.
fn write_private(path: &Path, bytes: &[u8], replace: bool) -> Result<()> {
    let dir = path.parent().ok_or_else(|| anyhow!("{} has no folder", path.display()))?;
    let name = path.file_name().ok_or_else(|| anyhow!("{} names no file", path.display()))?;
    let n = NEXT_TEMP.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = dir.join(format!(".{}.{}.{n}.tmp", name.to_string_lossy(), std::process::id()));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .with_context(|| format!("{}", tmp.display()))?;
    file.write_all(bytes).with_context(|| format!("{}", tmp.display()))?;
    file.sync_all().with_context(|| format!("{}", tmp.display()))?;
    drop(file);
    // A link is refused where a file exists, so nothing written meanwhile is replaced
    let placed = if replace { fs::rename(&tmp, path) } else { fs::hard_link(&tmp, path) };
    let _ = fs::remove_file(&tmp);
    match placed {
        Ok(()) => {}
        Err(e) if !replace && e.kind() == std::io::ErrorKind::AlreadyExists => {
            bail!("{} exists; it is not replaced", path.display())
        }
        Err(e) => return Err(e).with_context(|| format!("{}", path.display())),
    }
    fs::File::open(dir).and_then(|d| d.sync_all()).with_context(|| format!("sync {}", dir.display()))
}

fn write_record(path: &Path, record: &PartyRecord, replace: bool) -> Result<()> {
    record.check().context("the record does not check")?;
    let json = serde_json::to_string_pretty(record)?;
    PartyRecord::from_json(&json).context("the record does not read back")?;
    write_private(path, json.as_bytes(), replace)
}

fn server_values(path: &Path) -> Result<Vec<(String, String)>> {
    parse_env_text(&read_text(path)?).map_err(|e| anyhow!("{}: {e}", path.display()))
}

fn value_of(values: &[(String, String)], name: &str) -> Option<String> {
    values.iter().rev().find(|(n, _)| n == name).map(|(_, v)| v.trim().to_owned()).filter(|v| !v.is_empty())
}

fn ledger_key(value: &str) -> Result<String> {
    const ED25519_SPKI: [u8; 12] = [0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00];
    let raw = bs58::decode(value).into_vec().map_err(|_| anyhow!("LEDGER_SERVICE_PUBLIC_KEY is not base58"))?;
    let key = match raw.strip_prefix(&ED25519_SPKI) {
        Some(key) => key.to_vec(),
        None => raw,
    };
    ensure!(key.len() == 32, "LEDGER_SERVICE_PUBLIC_KEY is not an Ed25519 key");
    Ok(hex::encode(key))
}

fn market(text: &str) -> Result<Market> {
    let parts: Vec<&str> = text.split(',').map(str::trim).collect();
    let [id, base_admin, base_id, quote_admin, quote_id] = parts.as_slice() else {
        bail!("a market is <id>,<base admin>,<base id>,<quote admin>,<quote id>, not {text:?}");
    };
    let market = Market {
        market_id: (*id).to_owned(),
        // The agent names a market's venue after the market's id.
        pair_name: (*id).to_owned(),
        base: Instrument { admin: (*base_admin).to_owned(), id: (*base_id).to_owned() },
        quote: Instrument { admin: (*quote_admin).to_owned(), id: (*quote_id).to_owned() },
    };
    market.base.check()?;
    market.quote.check()?;
    ensure!(!market.market_id.is_empty(), "a market has an id");
    Ok(market)
}

/// A PROVISIONING record ordering an onboarding: the roots' public half, the signer's key files,
/// the server's values; with no hosts yet, which the first `ceremony run` reports.
pub fn new_record(args: &NewRecord<'_>) -> Result<PartyRecord> {
    ensure!(agent_store::token::is_lp(args.lp), "an LP is named lp-NN, with 2 to 4 digits");
    let roots: RootPub = serde_json::from_slice(&read_limited(args.root_pub)?)
        .map_err(|e| anyhow!("{} is not a root-pub.json: {e}", args.root_pub.display()))?;
    let root_keys = RootKeys { p384_spki: roots.p384_spki.clone(), mldsa65_spki: roots.mldsa65_spki.clone() };
    let [p384, mldsa65] = root_keys.public_keys()?;
    let fingerprints = [p384.canton_fingerprint(), mldsa65.canton_fingerprint()];
    ensure!(
        fingerprints == [roots.p384_fingerprint.clone(), roots.mldsa65_fingerprint.clone()],
        "root-pub.json's fingerprints are not its keys'"
    );
    let [p384_fp, mldsa65_fp] = &fingerprints;
    let namespace = message_signing::compute_decentralized_namespace(&[p384_fp.as_str(), mldsa65_fp.as_str()])?;
    ensure!(namespace == roots.namespace, "root-pub.json's namespace is not its keys'");
    let keys = crate::keys::load(args.keys)?;
    let spki = |key_ref: &str| -> Result<String> {
        keys.get(key_ref)
            .ok_or_else(|| anyhow!("no key file {key_ref} in {}", args.keys.display()))?
            .spki_hex()
    };
    let server = server_values(args.server_env)?;
    let value = |name: &str| {
        value_of(&server, name).ok_or_else(|| anyhow!("{name} is not in {}", args.server_env.display()))
    };
    let dso = value("DSO")?;
    let rules_bytes = agent_control::DEFAULT_LINKED_RULES.encode().map_err(|e| anyhow!("the default rules: {e:?}"))?;
    let rules = String::from_utf8(rules_bytes.clone())?.lines().map(str::to_owned).collect();
    let markets = args.markets.iter().map(|m| market(m)).collect::<Result<Vec<_>>>()?;
    let record = PartyRecord {
        schema: PARTY_RECORD_SCHEMA.into(),
        party_id: format!("{}::{namespace}", args.hint),
        network: args.network.into(),
        state: PartyState::Provisioning,
        ceremony_order: Some(CeremonyKind::Onboarding),
        lp_id: args.lp.into(),
        caller: crate::tokens::principal(args.lp),
        caller_instances: Vec::new(),
        op_keys: KeySlots {
            current: OpKeys {
                p384_ref: args.op_p384.into(),
                mldsa65_ref: args.op_mldsa65.into(),
                p384_spki: spki(args.op_p384)?,
                mldsa65_spki: spki(args.op_mldsa65)?,
            },
            pending: None,
            previous: None,
        },
        quote_key: KeySlots {
            current: QuoteKey { key_ref: args.quote.into(), spki: spki(args.quote)? },
            pending: None,
            previous: None,
        },
        root_keys: KeySlots { current: root_keys, pending: None, previous: None },
        op_cert: None,
        root_links: Vec::new(),
        dnd_serial: 0,
        ptp_serial: 0,
        rules_sha256: document_sha256(&rules_bytes),
        rules,
        policy_mode: if args.observe { PolicyMode::Observe } else { PolicyMode::Enforce },
        paused: false,
        quote_limits: QuoteLimits { max_validity_secs: 300, max_per_minute: 120 },
        count_caps: CountCaps { issue_tickets_per_day: 50, split_holdings_per_day: 50, session_certs_per_hour: 30 },
        markets,
        venue_provider: value("PARTY_SETTLEMENT_OPERATOR")?,
        cc: Instrument { admin: dso, id: CC_INSTRUMENT_ID.into() },
        platform: PlatformPins {
            fee: Some(value("PARTY_FEE")?),
            prepaid_traffic: Some(value("PARTY_PREPAID_TRAFFIC")?),
            traffic_fee: Some(value("PARTY_TRAFFIC_FEE")?),
        },
        ledger_service_key: ledger_key(&value("LEDGER_SERVICE_PUBLIC_KEY")?)?,
        hosting: Hosting { hosts: Vec::new(), confirmation_threshold: 1 },
        pcr_manifests: Vec::new(),
        ceremony_response: None,
        owner_keys: None,
    };
    record.check().context("the new record does not check")?;
    Ok(record)
}

/// Writes a new record as `<records>/<lp>.json`; an existing file is never replaced, nor is a
/// record written for an LP or a party another record names.
pub fn write_new_record(records: &Path, record: &PartyRecord) -> Result<PathBuf> {
    let _lock = folder_lock(records)?;
    for entry in std::fs::read_dir(records).with_context(|| format!("record folder {}", records.display()))? {
        let existing = entry?.path();
        if existing.extension().and_then(|e| e.to_str()) != Some("json") || !existing.is_file() {
            continue;
        }
        let other = read_record(&existing)?;
        ensure!(
            other.lp_id != record.lp_id && other.party_id != record.party_id,
            "{} already names {} or its party",
            existing.display(),
            record.lp_id
        );
    }
    let path = records.join(format!("{}.json", record.lp_id));
    write_record(&path, record, false)?;
    Ok(path)
}

fn host(text: &str) -> Result<Host> {
    let (uid, permission) = text
        .rsplit_once('=')
        .ok_or_else(|| anyhow!("a host is <participant uid>=confirmation|observation, not {text:?}"))?;
    let permission = match permission {
        "confirmation" => 2,
        "observation" => 3,
        other => bail!("a host's permission is confirmation or observation, not {other:?}"),
    };
    ensure!(
        uid.split_once("::").is_some_and(|(name, rest)| !name.is_empty() && !rest.is_empty()) && uid.len() <= 512,
        "{uid:?} is not a participant uid"
    );
    Ok(Host { participant_uid: uid.to_owned(), permission, onboarding: false })
}

/// The hosting of a party still provisioning, as the server's first registration reported it.
pub fn set_hosting(path: &Path, hosts: &[String], threshold: u32) -> Result<PartyRecord> {
    let _lock = lock_beside(path)?;
    let mut record = read_record(path)?;
    ensure!(record.state == PartyState::Provisioning, "only a provisioning record's hosting is set here; a live party's changes by ceremony");
    let hosts = hosts.iter().map(|h| host(h)).collect::<Result<Vec<_>>>()?;
    ensure!(!hosts.is_empty(), "name at least one host");
    let mut uids = std::collections::HashSet::new();
    ensure!(hosts.iter().all(|h| uids.insert(h.participant_uid.as_str())), "a host is named twice");
    let confirming = hosts.iter().filter(|h| h.permission == 2).count();
    ensure!(
        threshold >= 1 && usize::try_from(threshold).is_ok_and(|t| t <= confirming),
        "the threshold is 1 to the number of confirming hosts ({confirming})"
    );
    record.hosting = Hosting { hosts, confirmation_threshold: threshold };
    write_record(path, &record, true)?;
    Ok(record)
}

/// Orders `kind` and puts the record in the state it needs; refused while an answer is held.
/// An onboarding is ordered only on a record that never was onboarded, any other ceremony only
/// on an active party, or again from the state the same order put it in.
pub fn set_order(path: &Path, kind: CeremonyKind) -> Result<PartyRecord> {
    let _lock = lock_beside(path)?;
    let mut record = read_record(path)?;
    ensure!(record.ceremony_response.is_none(), "the record holds an answer: close its ceremony first");
    let again = record.ceremony_order == Some(kind) && record.state == kind.required_state();
    let allowed = match kind {
        CeremonyKind::Onboarding => {
            record.state == PartyState::Provisioning && record.op_cert.is_none() && (record.dnd_serial, record.ptp_serial) == (0, 0)
        }
        CeremonyKind::OwnerKeys => bail!("this signer takes no payment orders, so it orders no owner_keys ceremony"),
        _ => record.state == PartyState::Active || again,
    };
    ensure!(
        allowed,
        "a {} ceremony is not ordered on a record in state {:?}",
        kind.as_str(),
        record.state
    );
    record.state = kind.required_state();
    record.ceremony_order = Some(kind);
    write_record(path, &record, true)?;
    Ok(record)
}

fn request_of(path: &Path, sha256: &str) -> Result<Vec<u8>> {
    ensure!(sha256.len() == 64 && sha256.bytes().all(|b| b.is_ascii_hexdigit()), "not a SHA-256 in hex");
    let dir = path.parent().ok_or_else(|| anyhow!("{} has no folder", path.display()))?;
    let request = dir.join("ceremonies").join(format!("{}.json", sha256.to_ascii_lowercase()));
    let bytes = read_limited(&request)
        .with_context(|| format!("the signer keeps no request {sha256}: was it submitted to this signer?"))?;
    ensure!(document_sha256(&bytes).eq_ignore_ascii_case(sha256), "{} is not the request it is named for", request.display());
    Ok(bytes)
}

/// Takes the roots' answer into the record, once it answers the request this signer kept for the
/// ordered ceremony, with valid signatures.
pub fn import_response(path: &Path, response: &Path) -> Result<PartyRecord> {
    let _lock = lock_beside(path)?;
    let mut record = read_record(path)?;
    let response = CeremonyResponse::from_json(&read_limited(response)?)?;
    let request = request_of(path, &response.request_sha256)?;
    signing_gate::ceremony::check_held(&record, &request, &response)?;
    record.ceremony_response = Some(response);
    write_record(path, &record, true)?;
    Ok(record)
}

/// Closes the ceremony whose answer the record holds: the new keys, serials and op-cert.
pub fn close_ceremony(path: &Path) -> Result<PartyRecord> {
    let _lock = lock_beside(path)?;
    let record = read_record(path)?;
    let response = record
        .ceremony_response
        .clone()
        .ok_or_else(|| anyhow!("the record holds no answer: import it first"))?;
    let request = request_of(path, &response.request_sha256)?;
    let closed = signing_gate::ceremony::close(&record, &request, &response)?;
    write_record(path, &closed, true)?;
    Ok(closed)
}

/// Writes the agent's config for the record's party: the server's values, its network, party and
/// roots, and agent.toml. A private key or the control marker is refused, never dropped.
pub fn put_config(path: &Path, server_env: &Path, agent_toml: Option<&Path>, store: Option<&Path>) -> Result<PathBuf> {
    let _lock = lock_beside(path)?;
    let record = read_record(path)?;
    let mut env: Vec<(String, String)> = Vec::new();
    for (name, value) in server_values(server_env)? {
        ensure!(
            !RESERVED_ENV.contains(&name.as_str()) && name != MARKER_ENV,
            "{} sets {name}, which a config may not hold",
            server_env.display()
        );
        env.retain(|(n, _)| *n != name);
        env.push((name, value));
    }
    let own = [
        ("CANTON_CHAIN", record.network.clone()),
        ("PARTY_AGENT", record.party_id.clone()),
        ("PARTY_AGENT_KEY_SPEC", "composite".to_owned()),
        ("PARTY_AGENT_ROOT_P384_PUBLIC_KEY", record.root_keys.current.p384_spki.clone()),
        ("PARTY_AGENT_ROOT_MLDSA65_PUBLIC_KEY", record.root_keys.current.mldsa65_spki.clone()),
    ];
    for (name, value) in own {
        env.retain(|(n, _)| n != name);
        env.push((name.to_owned(), value));
    }
    let toml = agent_toml.map(read_text).transpose()?;
    let config = AgentConfig {
        env,
        agent_toml: toml,
        version: Version::new("new").map_err(|e| anyhow!("{e}"))?,
    };
    check_config(&config).map_err(|e| anyhow!("the config does not check: {e}"))?;
    let records = path.parent().ok_or_else(|| anyhow!("{} has no folder", path.display()))?;
    let dir = store
        .unwrap_or(records)
        .join("config")
        .join(&record.network)
        .join(agent_store::dir::party_folder(&record.party_id).map_err(|e| anyhow!("{e}"))?);
    fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir).with_context(|| format!("{}", dir.display()))?;
    let mut text = String::new();
    for (name, value) in &config.env {
        text.push_str(name);
        text.push('=');
        text.push_str(value);
        text.push('\n');
    }
    write_private(&dir.join("env"), text.as_bytes(), true)?;
    match &config.agent_toml {
        Some(toml) => write_private(&dir.join("agent.toml"), toml.as_bytes(), true)?,
        None => {
            let _ = fs::remove_file(dir.join("agent.toml"));
        }
    }
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_markets_and_keys_parse_strictly() {
        let confirming = host("PAR::silvana::1220aa=confirmation").unwrap();
        assert_eq!((confirming.participant_uid.as_str(), confirming.permission), ("PAR::silvana::1220aa", 2));
        assert_eq!(host("PAR::x::1220bb=observation").unwrap().permission, 3);
        assert_eq!(host("silvana::1220aa=confirmation").unwrap().participant_uid, "silvana::1220aa", "kept as given");
        for bad in ["PAR::x", "PAR::x=submission", "nocolons=confirmation", "::1220=confirmation"] {
            assert!(host(bad).is_err(), "{bad}");
        }
        let dso = format!("DSO::1220{}", "c".repeat(64));
        let usdc = format!("test-token-1::1220{}", "e".repeat(64));
        let parsed = market(&format!("CC-USDC,{dso},Amulet,{usdc},USDC")).unwrap();
        assert_eq!((parsed.market_id.as_str(), parsed.pair_name.as_str()), ("CC-USDC", "CC-USDC"));
        assert!(market("CC-USDC,x,Amulet").is_err());
        assert!(ledger_key("not base58 0OIl").is_err());
        let stand_in = test_keys::dummy::<32>("admin.ledger_key");
        assert_eq!(ledger_key(&bs58::encode(stand_in).into_string()).unwrap(), hex::encode(stand_in));
    }
}
