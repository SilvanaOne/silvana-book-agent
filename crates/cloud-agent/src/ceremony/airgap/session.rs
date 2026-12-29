//! The commands that work in a folder which may be a USB stick's: a root key, pasted once, signs the
//! requests that come to it.

use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use agent_control::PartyId;
use agent_logic::clock;
use agent_logic::signer::root_seed::RootSeed;
use anyhow::{Context as _, Result, anyhow, ensure};
use message_signing::PartyPublicKey;
use tokio::time::MissedTickBehavior;

use super::clipboard::{Clipboard, Emptied};
use super::{
    Checked, NO_TERMINAL, ROOT_PUB_FILE, RootPub, describe_root, ensure_absent, ensure_can_make_root, entry_name,
    founding, make_root, paste_root, read_public, shown, write_public,
};
use crate::control::prompt::Prompter;

/// How long a session keeps its key, from the paste on.
pub(super) const SESSION_LIMIT: Duration = Duration::from_secs(4 * 60 * 60);
/// Between two looks at the folder.
pub(super) const LOOK_EVERY: Duration = Duration::from_secs(1);
/// How often a session asks for the phrase of one request.
const PHRASE_TRIES: usize = 3;

fn ensure_folder(dir: &Path) -> Result<()> {
    let there = fs::metadata(dir).is_ok_and(|meta| meta.is_dir());
    ensure!(there, "there is no folder {}: is the stick in?", dir.display());
    Ok(())
}

/// A request in the folder, and the file its answer goes to.
struct Waiting {
    name: String,
    request: PathBuf,
    response: PathBuf,
}

/// The requests in `dir` that have no answer there, in the order of their names.
fn unanswered(dir: &Path) -> std::io::Result<Vec<Waiting>> {
    let mut waiting = Vec::new();
    for entry in fs::read_dir(dir)? {
        let Ok(name) = entry?.file_name().into_string() else { continue };
        let Some(rest) = name.strip_prefix("request-").filter(|rest| rest.ends_with(".json")) else { continue };
        let response = dir.join(format!("response-{rest}"));
        if fs::symlink_metadata(&response).is_err() {
            waiting.push(Waiting { request: dir.join(&name), response, name });
        }
    }
    waiting.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(waiting)
}

/// What the root key's entry is called and its public keys, as far as the public file and the first
/// good request in `dir` tell.
fn named_in(dir: &Path) -> Result<(String, Option<[PartyPublicKey; 2]>)> {
    let public = dir.join(ROOT_PUB_FILE);
    let held = match fs::symlink_metadata(&public) {
        Ok(_) => Some(read_public(&public)?.public_keys()?),
        Err(_) => None,
    };
    let asked = unanswered(dir)
        .with_context(|| format!("folder {}", dir.display()))?
        .iter()
        .filter_map(|waiting| Checked::read(&waiting.request).ok())
        .find(|request| held.as_ref().is_none_or(|held| request.roots == *held));
    let party = asked.as_ref().map_or("...", |request| request.party.hint()).to_owned();
    Ok(match held.or(asked.map(|request| request.roots)) {
        Some(keys) => (format!("'{}'", entry_name(&party, &keys)?), Some(keys)),
        None => ("the root key's entry".into(), None),
    })
}

/// The pasted key that `dir` tells of, and whether its public file had to be written there.
async fn open_root(
    dir: &Path,
    prompter: &dyn Prompter,
    clipboard: &dyn Clipboard,
    out: &mut (dyn Write + Send),
) -> Result<(RootSeed, RootPub, bool)> {
    ensure_folder(dir)?;
    let (entry, wanted) = named_in(dir)?;
    let path = dir.join(ROOT_PUB_FILE);
    let pasted = paste_root(&entry, wanted.as_ref(), prompter, clipboard, out).await;
    let missing = fs::symlink_metadata(&path).is_err();
    let root = pasted.map_err(|e| match missing {
        true => e,
        false => e.context(format!("{} names the key to paste; move that file away if it is another party's", path.display())),
    })?;
    let public = RootPub::of(&root)?;
    if missing {
        write_public(&path, &public, out)?;
    } else {
        ensure!(read_public(&path)? == public, "{} is of another root key, or damaged", path.display());
    }
    describe_root(&public, out)?;
    Ok((root, public, missing))
}

/// Writes the public file of a pasted root key into `dir`, unless it is there, and shows the key's
/// fingerprints; with `party`, also whether the key founded it.
pub async fn root_pub(
    dir: &Path,
    party: Option<&str>,
    prompter: &dyn Prompter,
    clipboard: &dyn Clipboard,
    out: &mut (dyn Write + Send),
) -> Result<RootPub> {
    ensure!(prompter.interactive(), NO_TERMINAL);
    // Before any check: the key may be on the clipboard already.
    let _emptied = Emptied(clipboard);
    let party = party.map(PartyId::parse).transpose().map_err(|_| anyhow!("--party is a whole party id, name::1220..."))?;
    let (root, public, _) = open_root(dir, prompter, clipboard, out).await?;
    let keys = root.public_keys();
    writeln!(out, "Its entry:      {}", entry_name("...", &keys)?)?;
    if let Some(party) = party {
        writeln!(out, "{party}: {}", founding(&party, &keys)?)?;
    }
    Ok(public)
}

/// Signs the requests that come to `dir` with one root key: a new one of the party named `new`, or the
/// one that is pasted. It ends when Enter is pressed, and [`SESSION_LIMIT`] after the paste.
pub async fn session(
    dir: &Path,
    new: Option<&str>,
    prompter: &dyn Prompter,
    clipboard: &dyn Clipboard,
    out: &mut (dyn Write + Send),
) -> Result<()> {
    ensure!(prompter.interactive(), NO_TERMINAL);
    // Before any check: the key may be on the clipboard already.
    let emptied = Emptied(clipboard);
    let (root, party, written) = match new {
        Some(name) => {
            ensure_can_make_root(name, prompter)?;
            ensure_folder(dir)?;
            let path = dir.join(ROOT_PUB_FILE);
            ensure_absent(&path)
                .context("to go on with the key of this folder leave out --new; for a new party move its file away")?;
            let (root, public) = make_root(&path, name, prompter, clipboard, out).await?;
            (root, Some(format!("{name}::{}", public.namespace)), true)
        }
        None => {
            let (root, _, written) = open_root(dir, prompter, clipboard, out).await?;
            (root, None, written)
        }
    };
    let ends = clock::now_secs().saturating_add(SESSION_LIMIT.as_secs());
    drop(emptied);
    Session { dir, root, ends, party, network: None, left: BTreeSet::new(), written }.run(prompter, out).await
}

/// A root key in memory and what it signs for; dropped with the key on every way out.
pub(super) struct Session<'a> {
    pub(super) dir: &'a Path,
    pub(super) root: RootSeed,
    /// When its time is over by the machine's clock, which goes on while the machine sleeps.
    pub(super) ends: u64,
    /// The new key's party, or that of the first request confirmed.
    pub(super) party: Option<String>,
    /// That of the first request confirmed.
    pub(super) network: Option<String>,
    /// Names and digests of the requests left without an answer since the folder came.
    pub(super) left: BTreeSet<(String, String)>,
    /// Whether the folder holds something new to carry back.
    pub(super) written: bool,
}

impl Session<'_> {
    /// Until Enter is pressed or its time is over.
    pub(super) async fn run(self, prompter: &dyn Prompter, out: &mut (dyn Write + Send)) -> Result<()> {
        let ended = tokio::time::timeout(SESSION_LIMIT, self.wait_and_sign(prompter, out)).await;
        if !ended.unwrap_or(Ok(false))? {
            writeln!(out, "\nThe time for this session is over.")?;
        }
        writeln!(out, "The session has ended: the key is no longer in memory.")?;
        Ok(())
    }

    /// Whether Enter ended it.
    async fn wait_and_sign(mut self, prompter: &dyn Prompter, out: &mut (dyn Write + Send)) -> Result<bool> {
        let mut looks = tokio::time::interval(LOOK_EVERY);
        looks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut news = true;
        loop {
            looks.tick().await;
            if self.over() {
                return Ok(false);
            }
            news |= self.look(prompter, out).await?;
            if std::mem::take(&mut news) {
                prompter.forget_typed();
                if std::mem::take(&mut self.written) {
                    writeln!(out, "\nThe stick may be carried back now: eject it first.")?;
                }
                writeln!(out, "Waiting for requests in {}. Press Enter to end the session.", self.dir.display())?;
            }
            match prompter.line(LOOK_EVERY).await? {
                Some(line) if line.trim().is_empty() => return Ok(true),
                Some(_) => writeln!(out, "Nothing is asked now. Press Enter alone to end the session.")?,
                None => {}
            }
        }
    }

    fn over(&self) -> bool {
        clock::now_secs() >= self.ends
    }

    /// Goes through the requests that wait in the folder; whether there was any to show or refuse.
    async fn look(&mut self, prompter: &dyn Prompter, out: &mut (dyn Write + Send)) -> Result<bool> {
        let Ok(waiting) = unanswered(self.dir) else {
            // The stick is out: what was left without an answer is shown again once it is back.
            self.left.clear();
            return Ok(false);
        };
        let mut any = false;
        for Waiting { name, request, response } in waiting {
            let Ok(json) = Checked::bytes(&request) else { continue };
            let seen = (name, signing_gate::record::document_sha256(&json));
            if self.left.contains(&seen) {
                continue;
            }
            any = true;
            writeln!(out, "\n{}", shown(&seen.0))?;
            if let Err(e) = self.answer(json, &response, prompter, out).await {
                writeln!(out, "No answer to {}: {}", shown(&seen.0), shown(&format!("{e:#}")))?;
                writeln!(out, "To see it again, take the stick out and put it back.")?;
                self.left.insert(seen);
            }
        }
        Ok(any)
    }

    async fn answer(
        &mut self,
        json: Vec<u8>,
        response: &Path,
        prompter: &dyn Prompter,
        out: &mut (dyn Write + Send),
    ) -> Result<()> {
        let checked = Checked::of(json)?;
        self.ensure_ours(&checked)?;
        checked.show(out)?;
        prompter.forget_typed();
        let mut tries = 1usize;
        while let Err(e) = checked.confirm(prompter, out).await {
            if tries >= PHRASE_TRIES {
                return Err(e);
            }
            tries = tries.saturating_add(1);
            writeln!(out, "{e:#}")?;
        }
        ensure!(!self.over(), "the time for this session is over");
        self.party = Some(checked.request.party_id.clone());
        self.network = Some(checked.request.network.clone());
        checked.sign(&self.root, None, response, out)?;
        self.written = true;
        Ok(())
    }

    /// Refuses what this session's one root key does not sign, or not for the party it has signed for.
    fn ensure_ours(&self, checked: &Checked) -> Result<()> {
        let request = &checked.request;
        ensure!(
            request.keys.new_root.is_none(),
            "a {} needs a second root key: sign it with 'airgap sign'",
            request.kind.as_str()
        );
        ensure!(checked.roots == self.root.public_keys(), "it is for another root key than this session's");
        for (ours, its) in [(&self.party, &request.party_id), (&self.network, &request.network)] {
            if let Some(ours) = ours {
                ensure!(ours == its, "it is for {its}, and this session is for {ours}");
            }
        }
        Ok(())
    }
}
