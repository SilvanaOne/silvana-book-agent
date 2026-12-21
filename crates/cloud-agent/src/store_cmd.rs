//! `cloud-agent store`: an agent's state moved from its folder into its signer's store, or back,
//! with every lease held so nothing else runs meanwhile.

#![cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use agent_logic::state::Snapshot;
use agent_logic::store::{EXPORTED, Expect, IMPORT_INCOMPLETE, LeaseBusy, LeaseGuard, MAX_VALUE, StateKey, StoreError, StoreHandle, lease};
use anyhow::{Context as _, Result, anyhow, ensure};
use clap::Subcommand;
use sha2::{Digest as _, Sha256};

/// `cloud-agent store` commands; they run in signer mode, with the agent and its commands stopped.
#[derive(Subcommand, Debug, Clone)]
pub enum StoreCommands {
    /// Copy an agent folder's state into the store, which must hold none; the folder is left as it is
    Import {
        /// The agent folder: its .env, agent-state.json, control/, usdcx/ and ceremonies/
        #[arg(long)]
        from: PathBuf,
    },
    /// Copy the store's state into a new folder, for going back to disk mode
    Export {
        /// A folder that does not exist yet
        #[arg(long)]
        to: PathBuf,
        /// mainnet or testnet: where the USDCx logs go, when the store holds any
        #[arg(long)]
        usdcx_network: Option<String>,
    },
    /// The fill in progress
    #[command(subcommand)]
    Fill(FillCommands),
}

#[derive(clap::Subcommand, Debug, Clone)]
pub enum FillCommands {
    /// End the saved round of unknown outcome: as not committed, or with --committed as filled
    Clear {
        /// The round committed: count it as filled (atomic rounds; a V1 round is resolved by rerunning the fill)
        #[arg(long)]
        committed: bool,
    },
}

/// Every lease of the agent's state: holding them all means nothing else runs.
const ALL_LEASES: [&str; 9] = [
    lease::AGENT,
    lease::CONTROL,
    lease::COUNTERS,
    lease::USDCX_BURNS,
    lease::USDCX_DEPOSITS,
    lease::USDCX_ONBOARD,
    lease::FILL,
    lease::SESSIONS,
    lease::CEREMONIES,
];
const SINGLE_FILES: [&str; 2] = ["net-positions.json", "traffic-topup-payment.json"];
const USDCX_FILES: [&str; 3] = ["burns.json", "deposits.json", "onboard.json"];
const USDCX_NETWORKS: [&str; 2] = ["mainnet", "testnet"];
const STATE_FILE: &str = "agent-state.json";
const SESSIONS_DIR: &str = "agent-state.json.sessions";
const SESSION_INDEX: &str = "sessions/expiry.json";
/// How deep import looks into control/ and ceremonies/.
const MAX_DEPTH: usize = 2;

/// Runs `command` with every lease held, writing what it did to `out`.
pub async fn run(command: StoreCommands, out: &mut impl Write) -> Result<()> {
    let store = agent_logic::store::installed()
        .ok_or_else(|| anyhow!("`cloud-agent store` runs in signer mode: SIGNER_MODE=remote with SIGNER_JWT"))?;
    if let StoreCommands::Fill(FillCommands::Clear { committed }) = command {
        return clear_fill(&store, committed, out).await;
    }
    let held = take_all(&store).await?;
    let done = match command {
        StoreCommands::Import { from } => import(&store, &from, out),
        StoreCommands::Export { to, usdcx_network } => export(&store, &to, usdcx_network.as_deref(), out),
        StoreCommands::Fill(_) => Ok(()),
    };
    for guard in held {
        let _ = guard.release().await;
    }
    done
}

/// Under the fill lease alone: a fill command must not run, the agent may.
async fn clear_fill(store: &StoreHandle, committed: bool, out: &mut impl Write) -> Result<()> {
    let guard = store.lease(lease::FILL, Duration::ZERO).await.map_err(|e| match e.downcast_ref::<LeaseBusy>() {
        Some(_) => anyhow!("the fill lease is held: stop the fill command first"),
        None => e,
    })?;
    let party = store.scope().party().to_string();
    let done = crate::fill_loop::clear_round(store, &party, committed);
    let _ = guard.release().await;
    writeln!(out, "{}", done?)?;
    Ok(())
}

async fn take_all(store: &StoreHandle) -> Result<Vec<LeaseGuard>> {
    let mut held = Vec::new();
    for name in ALL_LEASES {
        match store.lease(name, Duration::ZERO).await {
            Ok(guard) => held.push(guard),
            Err(e) => {
                for guard in held {
                    let _ = guard.release().await;
                }
                return Err(match e.downcast_ref::<LeaseBusy>() {
                    Some(_) => anyhow!("the {name} lease is held: stop the agent and its commands first"),
                    None => e,
                });
            }
        }
    }
    Ok(held)
}

fn key(text: &str) -> Result<StateKey> {
    StateKey::new(text).map_err(|e| anyhow!("{text} cannot be a key of the store ({})", e.code()))
}

fn refused(what: &str, e: &StoreError) -> anyhow::Error {
    anyhow!("the store refused {what} ({})", e.code())
}

/// A file import copies, read before anything is written.
struct Planned {
    key: StateKey,
    bytes: Vec<u8>,
    from: PathBuf,
}

fn plan(planned: &mut Vec<Planned>, path: PathBuf, key: StateKey) -> Result<()> {
    let len = match std::fs::metadata(&path) {
        Ok(meta) => meta.len(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
    };
    ensure!(
        usize::try_from(len).is_ok_and(|n| n <= MAX_VALUE),
        "{} is {len} bytes, more than the store keeps in one value",
        path.display()
    );
    let bytes = std::fs::read(&path).with_context(|| format!("read {}", path.display()))?;
    planned.push(Planned { key, bytes, from: path });
    Ok(())
}

/// The files of `dir` and the folders `wanted` names, as keys under `prefix`.
fn plan_tree(planned: &mut Vec<Planned>, dir: &Path, prefix: &str, wanted: fn(&str, bool) -> bool, depth: usize) -> Result<()> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("read {}", dir.display())),
    };
    for entry in entries {
        let entry = entry.with_context(|| format!("read {}", dir.display()))?;
        let path = entry.path();
        let name = entry.file_name().into_string().map_err(|_| anyhow!("{} has a name that is not text", path.display()))?;
        let is_dir = entry.file_type().with_context(|| format!("read {}", path.display()))?.is_dir();
        if !wanted(&name, is_dir) {
            continue;
        }
        if is_dir {
            if depth < MAX_DEPTH {
                plan_tree(planned, &path, &format!("{prefix}/{name}"), wanted, depth.saturating_add(1))?;
            }
            continue;
        }
        plan(planned, path, key(&format!("{prefix}/{name}"))?)?;
    }
    Ok(())
}

/// control/'s files without its locks, temporary files, set-aside copies and op-cert.
fn wanted_control(name: &str, is_dir: bool) -> bool {
    if is_dir {
        return matches!(name, "policies" | "evidence");
    }
    let skipped = [".lock", ".tmp", ".bak"].iter().any(|end| name.ends_with(end));
    !skipped && !name.starts_with('.') && name != "op-cert.json" && name != "moved_from.json"
}

fn wanted_ceremony(name: &str, is_dir: bool) -> bool {
    !is_dir && !name.starts_with('.') && !name.ends_with(".tmp")
}

/// The party's USDCx folder under `from`, on whichever network holds one.
fn usdcx_dir(from: &Path, party: &str) -> Result<Option<PathBuf>> {
    let component = agent_logic::store::disk::file_component(party);
    let found: Vec<PathBuf> = USDCX_NETWORKS
        .iter()
        .map(|net| from.join("usdcx").join(net).join(&component))
        .filter(|dir| dir.is_dir())
        .collect();
    ensure!(found.len() <= 1, "{} holds USDCx logs of this party on both networks", from.display());
    Ok(found.into_iter().next())
}

fn import(store: &StoreHandle, from: &Path, out: &mut impl Write) -> Result<()> {
    ensure!(from.is_dir(), "{} is not a folder", from.display());
    let existing = store.list_blocking("").map_err(|e| refused("the listing", &e))?;
    // An import cut short may be run again over what it wrote; an exported store is replaced.
    let again = existing.iter().any(|k| k.as_str() == IMPORT_INCOMPLETE);
    let exported = existing.iter().any(|k| k.as_str() == EXPORTED);
    ensure!(
        existing.is_empty() || again || exported,
        "the store already holds this agent's state: import only into an empty store, or one `cloud-agent store export` marked"
    );
    let party = store.scope().party().to_string();
    check_folder_is_this_agents(store, from)?;
    let mut planned = Vec::new();
    for name in SINGLE_FILES {
        plan(&mut planned, from.join(name), key(name)?)?;
    }
    plan_tree(&mut planned, &from.join("control"), "control", wanted_control, 0)?;
    if let Some(dir) = usdcx_dir(from, &party)? {
        for name in USDCX_FILES {
            plan(&mut planned, dir.join(name), key(&format!("usdcx/{name}"))?)?;
        }
    }
    plan_tree(&mut planned, &from.join("ceremonies"), "ceremonies", wanted_ceremony, MAX_DEPTH)?;
    let env_file = from.join(".env");
    let marker = crate::read_env_value(&env_file, agent_logic::control_store::MARKER_ENV).filter(|m| !m.trim().is_empty());
    if let Some(marker) = marker {
        planned.push(Planned { key: key(agent_logic::control_store::MARKER_KEY)?, bytes: marker.trim().as_bytes().to_vec(), from: env_file });
    }
    let snapshot = agent_logic::state::load_state_strict(&from.join(STATE_FILE))?;

    let sentinel = key(IMPORT_INCOMPLETE)?;
    store.put_blocking(&sentinel, b"1\n", &Expect::Any).map_err(|e| refused("the import's start", &e))?;
    if exported && !again {
        for old in existing.iter().filter(|k| k.as_str() != EXPORTED && k.as_str() != IMPORT_INCOMPLETE) {
            store.delete_blocking(old, &Expect::Any).map_err(|e| refused(old.as_str(), &e))?;
        }
    }
    let expect = if again || exported { Expect::Any } else { Expect::Absent };
    for p in &planned {
        store.put_blocking(&p.key, &p.bytes, &expect).map_err(|e| refused(&p.from.display().to_string(), &e))?;
    }
    let sessions = agent_logic::signer::session::import_session_records(store, &from.join(SESSIONS_DIR))?;
    if let Some(state) = &snapshot {
        Snapshot::Store(store.clone()).save(state)?;
    }
    // In signer mode a fill reads its progress from its own key, not from the snapshot
    let fill = snapshot.as_ref().and_then(|s| s.fill_state.clone());
    if let Some(fill) = &fill {
        crate::fill_loop::save_fill_state_to(store, &party, fill.clone())?;
    }
    for p in &planned {
        let back = store.get_blocking(&p.key).map_err(|e| refused(&p.from.display().to_string(), &e))?;
        ensure!(
            back.is_some_and(|item| Sha256::digest(&item.value) == Sha256::digest(&p.bytes)),
            "{} did not read back as written",
            p.from.display()
        );
    }
    if let Some(state) = &snapshot {
        let back = Snapshot::Store(store.clone()).load()?.ok_or_else(|| anyhow!("{STATE_FILE} did not read back"))?;
        ensure!(serde_json::to_vec(&back)? == serde_json::to_vec(state)?, "{STATE_FILE} did not read back as written");
    }
    if let Some(fill) = &fill {
        let back = crate::fill_loop::load_fill_state_from(store, &party)?;
        ensure!(
            back.map(|b| serde_json::to_vec(&b)).transpose()? == Some(serde_json::to_vec(fill)?),
            "the fill in progress did not read back as written"
        );
    }
    if exported {
        store.delete_blocking(&key(EXPORTED)?, &Expect::Any).map_err(|e| refused("the export's mark", &e))?;
    }
    store.delete_blocking(&sentinel, &Expect::Any).map_err(|e| refused("the import's end", &e))?;
    let bytes = planned.iter().fold(0usize, |n, p| n.saturating_add(p.bytes.len()));
    let state = match (&snapshot, &fill) {
        (Some(_), Some(fill)) => format!(", agent-state.json, and the fill in progress (round {})", fill.round),
        (Some(_), None) => ", and agent-state.json".to_string(),
        (None, _) => String::new(),
    };
    writeln!(out, "Imported {} files ({bytes} bytes), {sessions} session records{state} from {}.", planned.len(), from.display())?;
    writeln!(out, "The folder is left as it was; remove it once the agent runs from the store.")?;
    Ok(())
}

/// The folder is this agent's: its party, its network, and a marker for a control store.
fn check_folder_is_this_agents(store: &StoreHandle, from: &Path) -> Result<()> {
    let (party, network) = (store.scope().party(), store.scope().network());
    let env_file = from.join(".env");
    if let Some(named) = crate::read_env_value(&env_file, "PARTY_AGENT").filter(|p| !p.trim().is_empty()) {
        ensure!(named.trim() == party, "{} is the folder of {}, not of this agent ({party})", from.display(), named.trim());
    }
    if let agent_logic::control_store::ChainNetwork::Mapped(net) =
        agent_logic::control_store::chain_network(crate::read_env_value(&env_file, "CANTON_CHAIN").as_deref())
    {
        ensure!(net.as_str() == network, "{} is on {}, the store on {network}", env_file.display(), net.as_str());
    }
    let marker = crate::read_env_value(&env_file, agent_logic::control_store::MARKER_ENV).filter(|m| !m.trim().is_empty());
    match marker {
        Some(marker) => ensure!(
            marker.trim().split(':').next() == Some(network),
            "{} marks a control store on another network than the store's {network}",
            env_file.display()
        ),
        None => ensure!(
            !from.join("control").join("head.json").exists(),
            "{} holds a control store but {} names no {}: add the marker it was linked with",
            from.display(),
            env_file.display(),
            agent_logic::control_store::MARKER_ENV
        ),
    }
    if let Some(state) = agent_logic::state::load_state_strict(&from.join(STATE_FILE))? {
        ensure!(state.party_id == party, "{STATE_FILE} in {} is of {}, not of this agent", from.display(), state.party_id);
    }
    Ok(())
}

/// Where a key goes in an exported folder; `None` for the store's own keys.
fn export_path(to: &Path, name: &str, party: &str, usdcx_network: Option<&str>) -> Result<Option<PathBuf>> {
    if SINGLE_FILES.contains(&name) || name.starts_with("control/") || name.starts_with("ceremonies/") {
        return Ok(Some(to.join(name)));
    }
    if let Some(file) = name.strip_prefix("usdcx/") {
        let net = usdcx_network.ok_or_else(|| anyhow!("the store holds USDCx logs: pass --usdcx-network mainnet or testnet"))?;
        ensure!(USDCX_NETWORKS.contains(&net), "--usdcx-network is mainnet or testnet");
        return Ok(Some(to.join("usdcx").join(net).join(agent_logic::store::disk::file_component(party)).join(file)));
    }
    if name != SESSION_INDEX
        && let Some(hex_id) = name.strip_prefix("sessions/").and_then(|rest| rest.strip_suffix(".json"))
    {
        let id = hex::decode(hex_id).ok().and_then(|bytes| String::from_utf8(bytes).ok());
        let id = id.filter(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'));
        return Ok(id.map(|id| to.join(SESSIONS_DIR).join(format!("{id}.json"))));
    }
    Ok(None)
}

fn export(store: &StoreHandle, to: &Path, usdcx_network: Option<&str>, out: &mut impl Write) -> Result<()> {
    ensure!(!to.exists(), "{} exists: export writes a new folder", to.display());
    let keys = store.list_blocking("").map_err(|e| refused("the listing", &e))?;
    ensure!(!keys.iter().any(|k| k.as_str() == IMPORT_INCOMPLETE), "a store import did not finish: run it again first");
    let party = store.scope().party().to_string();
    let mut written = 0usize;
    let mut marker = None;
    let mut fill = false;
    for k in &keys {
        let name = k.as_str();
        if name == agent_logic::control_store::MARKER_KEY {
            let item = store.get_blocking(k).map_err(|e| refused(name, &e))?;
            marker = item.map(|item| String::from_utf8_lossy(&item.value).trim().to_string());
            continue;
        }
        fill |= name == "fill-state.json";
        let Some(target) = export_path(to, name, &party, usdcx_network)? else {
            continue;
        };
        let item = store.get_blocking(k).map_err(|e| refused(name, &e))?.ok_or_else(|| anyhow!("{name} went while exporting"))?;
        crate::control::sync::write_new_private(&target, &item.value)?;
        written = written.saturating_add(1);
    }
    let snapshot = Snapshot::Store(store.clone()).load()?;
    if let Some(state) = &snapshot {
        crate::control::sync::write_new_private(&to.join(STATE_FILE), &serde_json::to_vec_pretty(state)?)?;
    }
    let state = if snapshot.is_some() { ", and agent-state.json" } else { "" };
    writeln!(out, "Exported {written} files{state} to {}.", to.display())?;
    if let Some(marker) = marker.filter(|m| !m.is_empty()) {
        writeln!(out, "Add to the folder's env file: AGENT_CONTROL_HEAD={marker}")?;
    }
    if fill {
        writeln!(out, "A fill's progress stays in the store: finish that fill in signer mode before moving.")?;
    }
    // From now on the folder is the agent's state: signer mode would run on an older copy
    let mark = format!("{}\n", to.display());
    store.put_blocking(&key(EXPORTED)?, mark.as_bytes(), &Expect::Any).map_err(|e| refused("the export's mark", &e))?;
    writeln!(
        out,
        "The store is marked exported: signer mode refuses to start on it until `cloud-agent store import --from {}` brings the state back.",
        to.display()
    )?;
    Ok(())
}

#[cfg(test)]
mod tests;
