use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_logic::sync::lock;
use signing_gate::local::sample;

use super::session::LOOK_EVERY;
use super::*;
use crate::control::prompt::Scripted;

mod ledger_key;
mod session;
mod terminal;

fn folder(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "airgap-{name}-{}-{}",
        std::process::id(),
        agent_logic::clock::now_micros_i64()
    ))
}

fn text(out: &[u8]) -> String {
    String::from_utf8_lossy(out).into_owned()
}

/// The sample roots' key as it is pasted, or the next ones'.
fn sample_key(next: bool) -> String {
    let (p384, mldsa65) = if next {
        (sample::NEXT_ROOT_P384_SEED, sample::NEXT_ROOT_MLDSA65_SEED)
    } else {
        (sample::ROOT_P384_SEED, sample::ROOT_MLDSA65_SEED)
    };
    let record = root_seed::assemble(&[p384; 48], &[mldsa65; 32]).unwrap();
    root_seed::record_to_hex(&record).to_string()
}

fn public_of(key: &str) -> RootPub {
    RootPub::of(&RootSeed::open(&root_seed::record_from_hex(key).unwrap()).unwrap()).unwrap()
}

/// The name by which a key is found again, from its public file alone.
fn entry_of(party: &str, public: &RootPub) -> String {
    format!("{party} root key {}", &public.namespace[..12])
}

/// Fails when 5 bytes in a row of `key` are in `text`.
fn assert_holds_none_of(text: &str, key: &str) {
    let (text, key) = (text.to_lowercase(), key.to_lowercase());
    for at in 0..=key.len() - 10 {
        assert!(!text.contains(&key[at..at + 10]), "a part of the key was written");
    }
}

fn files_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> =
        fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    names.sort();
    names
}

/// A clipboard of the test's own: what it holds, and everything put on it.
#[derive(Default)]
struct Board {
    held: Mutex<String>,
    puts: Mutex<Vec<String>>,
    /// The put that fails, counted from 0.
    fails: Option<usize>,
}

impl Board {
    fn held(&self) -> String {
        lock(&self.held).clone()
    }

    fn puts(&self) -> Vec<String> {
        lock(&self.puts).clone()
    }

    /// The new key: the only text put here that is not empty.
    fn key(&self) -> String {
        self.puts().into_iter().find(|text| !text.is_empty()).unwrap()
    }
}

impl Clipboard for Board {
    fn put(&self, text: &str) -> Result<()> {
        let mut puts = lock(&self.puts);
        puts.push(text.to_string());
        ensure!(self.fails != Some(puts.len() - 1), "the clipboard's program failed");
        *lock(&self.held) = text.to_string();
        Ok(())
    }

    fn take_back(&self, text: &str) -> Result<()> {
        if self.held() == text { self.put("") } else { Ok(()) }
    }
}

/// One answer of a [`Person`].
#[derive(Clone)]
enum Does {
    Types(&'static str),
    /// Saves what the clipboard holds in the password manager and presses Return.
    Saves,
    /// Copies the saved key from the password manager and pastes it; the clipboard was empty until then.
    Pastes,
    /// Copies this text from the password manager and pastes it.
    PastesOther(String),
    NeverAnswers,
    /// Does this and types nothing; at a prompt, before the next answer.
    Meanwhile(Arc<dyn Fn() + Send + Sync>),
    /// Types nothing for so long while a session waits.
    Idles(Duration),
}

/// A person at a terminal with a password manager; without an answer left, the wait ends.
struct Person<'a> {
    board: &'a Board,
    saved: Mutex<String>,
    does: Mutex<VecDeque<Does>>,
}

impl<'a> Person<'a> {
    fn new(board: &'a Board, does: impl IntoIterator<Item = Does>) -> Self {
        Self { board, saved: Mutex::default(), does: Mutex::new(does.into_iter().collect()) }
    }

    /// What is typed while a session waits for requests; nothing, once there is nothing left to do.
    async fn while_waiting(&self) -> Result<Option<String>> {
        assert_eq!(self.board.held(), "", "the clipboard is empty while a session waits");
        let does = lock(&self.does).pop_front();
        let mut idle = LOOK_EVERY;
        match does {
            None => {}
            Some(Does::Types(typed)) => return Ok(Some(typed.to_string())),
            Some(Does::Meanwhile(act)) => act(),
            Some(Does::Idles(time)) => idle = time,
            Some(_) => panic!("waiting, not asked"),
        }
        tokio::time::sleep(idle).await;
        Ok(None)
    }
}

#[async_trait::async_trait]
impl Prompter for Person<'_> {
    fn interactive(&self) -> bool {
        true
    }

    async fn line(&self, limit: Duration) -> Result<Option<String>> {
        if limit == LOOK_EVERY {
            return self.while_waiting().await;
        }
        assert_eq!(limit, Duration::from_secs(15 * 60));
        let next = || lock(&self.does).pop_front();
        let mut does = next();
        while let Some(Does::Meanwhile(act)) = &does {
            act();
            does = next();
        }
        let typed = match does {
            None => return Ok(None),
            Some(Does::Meanwhile(_) | Does::Idles(_)) => panic!("asked, not waiting"),
            Some(Does::NeverAnswers) => std::future::pending().await,
            Some(Does::Types(typed)) => typed.to_string(),
            Some(Does::Saves) => {
                *lock(&self.saved) = self.board.held();
                String::new()
            }
            Some(Does::Pastes) => {
                assert_eq!(self.board.held(), "", "the key can come from the password manager only");
                let saved = lock(&self.saved).clone();
                *lock(&self.board.held) = saved.clone();
                saved
            }
            Some(Does::PastesOther(text)) => {
                *lock(&self.board.held) = text.clone();
                text
            }
        };
        Ok(Some(typed))
    }
}

fn write_request(dir: &Path, request: &CeremonyRequest) -> (PathBuf, Vec<u8>) {
    let json = serde_json::to_vec_pretty(request).unwrap();
    let path = dir.join(format!("request-{}.json", agent_logic::clock::now_micros_i64()));
    fs::write(&path, &json).unwrap();
    (path, json)
}

/// Signs with `typed` as the phrase and then the sample roots' key, with `next_root` the next one's too.
async fn sign_with(
    dir: &Path,
    request: &CeremonyRequest,
    next_root: bool,
    typed: &'static str,
) -> (Result<String>, PathBuf, Vec<u8>, String) {
    let mut does = vec![Does::Types(typed), Does::PastesOther(sample_key(false))];
    does.extend(next_root.then(|| Does::PastesOther(sample_key(true))));
    sign_answering(dir, request, does).await
}

async fn sign_answering(
    dir: &Path,
    request: &CeremonyRequest,
    does: Vec<Does>,
) -> (Result<String>, PathBuf, Vec<u8>, String) {
    fs::create_dir_all(dir).unwrap();
    let (request_path, json) = write_request(dir, request);
    let response = dir.join(format!("response-{}.json", agent_logic::clock::now_micros_i64()));
    let mut out = Vec::new();
    let board = Board::default();
    let result = sign(&request_path, &response, &Person::new(&board, does), &board, &mut out).await;
    let shown = text(&out);
    for key in [sample_key(false), sample_key(true)] {
        assert_holds_none_of(&shown, &key);
        assert_holds_none_of(&format!("{result:?}"), &key);
    }
    assert_eq!(board.held(), "", "the clipboard is empty at the end");
    assert!(board.puts().iter().all(String::is_empty), "signing copies nothing");
    (result, response, json, shown)
}

fn read_response(path: &Path) -> CeremonyResponse {
    CeremonyResponse::from_json(&fs::read(path).unwrap()).unwrap()
}

/// `init_root` for the party `lp-1` with a clipboard and a person who does these things.
async fn init(dir: &Path, next: bool, board: &Board, does: Vec<Does>) -> (Result<RootPub>, String) {
    let mut out = Vec::new();
    let made = init_root(dir, "lp-1", next, &Person::new(board, does), board, &mut out).await;
    let shown = text(&out);
    for copied in board.puts().iter().filter(|copied| !copied.is_empty()) {
        assert_holds_none_of(&shown, copied);
        assert_holds_none_of(&format!("{made:?}"), copied);
    }
    assert_eq!(board.held(), "", "the clipboard is empty at the end");
    (made, shown)
}

#[tokio::test]
async fn a_new_key_goes_to_the_password_manager_and_only_its_public_file_is_written() {
    let dir = folder("init");
    let board = Board::default();
    let (made, shown) = init(&dir, false, &board, vec![Does::Types("yes"), Does::Saves, Does::Pastes]).await;
    let public = made.unwrap();
    let key = board.key();
    assert_eq!(public_of(&key), public);
    assert_eq!(board.puts(), [key.as_str(), "", ""], "copied once, emptied before the paste and at the end");

    assert_eq!(files_in(&dir), [ROOT_PUB_FILE]);
    let stored = fs::read_to_string(dir.join(ROOT_PUB_FILE)).unwrap();
    assert_eq!(serde_json::from_str::<RootPub>(&stored).unwrap(), public);
    assert_holds_none_of(&stored, &key);

    let entry = entry_of("lp-1", &public);
    let copied = format!("Copied: {}...{}. Save it as '{entry}', then press Return: ", &key[..2], &key[174..]);
    assert!(shown.contains(&copied), "{shown}");
    let named = format!("  {entry}\n");
    let steps: [&str; 6] = [&named, "Type 'yes'", &copied, "is empty again", "back from the password manager", "Wrote "];
    let at: Vec<usize> = steps.iter().map(|step| shown.find(step).unwrap()).collect();
    assert!(at.is_sorted(), "{shown}");

    let (again, _) = init(&dir, false, &Board::default(), vec![]).await;
    assert!(again.unwrap_err().to_string().contains("never replaced"));
    let does = vec![Does::Types("yes"), Does::Saves, Does::Pastes];
    let next = init(&dir, true, &Board::default(), does).await.0.unwrap();
    assert_ne!(next.namespace, public.namespace);
    assert_eq!(files_in(&dir), [NEXT_ROOT_PUB_FILE, ROOT_PUB_FILE]);
    fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn again_copies_the_same_key_once_more() {
    let dir = folder("again");
    let board = Board::default();
    let does = vec![
        Does::Types("yes"),
        Does::Types(""),
        Does::PastesOther(sample_key(false)),
        Does::Types(" again "),
        Does::Types("yes"),
        Does::Saves,
        Does::Pastes,
    ];
    let (made, shown) = init(&dir, false, &board, does).await;
    assert_eq!(made.unwrap(), public_of(&board.key()));
    assert_eq!(shown.matches("Type 'yes'").count(), 2, "{shown}");
    assert!(shown.contains("Not taken: this is another root key."), "{shown}");
    let key = board.key();
    assert_eq!(board.puts(), [key.as_str(), "", &key, "", ""]);
    fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn a_new_key_that_is_not_saved_is_void() {
    let dir = folder("void");
    let other = || Does::PastesOther(sample_key(false));
    let copied = || vec![Does::Types("yes"), Does::Saves];
    let cases = [
        (vec![], 0, "not confirmed within"),
        (vec![Does::Types("no")], 0, "not confirmed"),
        (vec![Does::Types("yes")], 1, "nothing was entered within"),
        (copied(), 1, "nothing was entered within"),
        ([copied(), vec![other(), other(), other(), Does::Pastes]].concat(), 1, "not pasted back in 3 tries"),
        (
            [copied(), vec![Does::Types(""), other()], vec![Does::Types("again")], copied(), vec![other()]].concat(),
            2,
            "not pasted back in 3 tries",
        ),
    ];
    for (does, copies, why) in cases {
        let board = Board::default();
        let (made, _) = init(&dir, false, &board, does).await;
        let err = format!("{:#}", made.unwrap_err());
        assert!(err.contains(VOID_KEY) && err.contains(why), "{err}");
        assert_eq!(board.puts().iter().filter(|text| !text.is_empty()).count(), copies);
        assert!(files_in(&dir).is_empty());
    }
    fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn a_clipboard_that_fails_voids_a_new_key() {
    let dir = folder("clipboard");
    for (fails, asked) in [(0, "then press Return"), (1, "back from the password manager")] {
        let board = Board { fails: Some(fails), ..Board::default() };
        let (made, shown) = init(&dir, false, &board, vec![Does::Types("yes"), Does::Saves, Does::Pastes]).await;
        let err = format!("{:#}", made.unwrap_err());
        assert!(err.contains(VOID_KEY) && err.contains("the clipboard's program failed"), "{err}");
        assert!(!shown.contains(asked), "{shown}");
        assert!(files_in(&dir).is_empty());
    }
    fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn a_stop_empties_the_clipboard() {
    let dir = folder("stop");
    let does = [
        vec![Does::Types("yes"), Does::NeverAnswers],
        vec![Does::Types("yes"), Does::Saves, Does::PastesOther(sample_key(false)), Does::NeverAnswers],
    ];
    for does in does {
        let (board, mut out) = (Board::default(), Vec::new());
        let person = Person::new(&board, does);
        let mut work = Box::pin(init_root(&dir, "lp-1", false, &person, &board, &mut out));
        assert!(tokio::time::timeout(Duration::from_millis(100), &mut work).await.is_err(), "it waits for an answer");
        assert_ne!(board.held(), "");
        drop(work);
        assert_eq!(board.held(), "");
        assert!(files_in(&dir).is_empty());
    }
    fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn only_the_name_part_of_a_party_id_names_a_key() {
    let dir = folder("name");
    let whole = format!("lp-1::1220{}", "0".repeat(64));
    let long = "a".repeat(300);
    for name in ["", "lp 1", "lp-1::", "lp:1", "lp\n1", "lp'1", whole.as_str(), long.as_str()] {
        let board = Board::default();
        let refused = init_root(&dir, name, false, &Person::new(&board, []), &board, &mut Vec::new()).await;
        assert!(refused.unwrap_err().to_string().contains("before '::'"), "{name:?}");
        assert!(board.puts().is_empty() && !dir.exists(), "refused before a key is made");
    }
    for name in ["lp-1", "Silvana_LP-01"] {
        let board = Board::default();
        let does = [Does::Types("yes"), Does::Saves, Does::Pastes];
        let mut out = Vec::new();
        let public = init_root(&dir, name, false, &Person::new(&board, does), &board, &mut out).await.unwrap();
        assert!(text(&out).contains(&entry_of(name, &public)));
        fs::remove_dir_all(&dir).unwrap();
    }
}

#[test]
fn a_key_is_named_by_its_party_and_never_by_a_file() {
    #[derive(clap::Parser)]
    struct Airgap {
        #[command(subcommand)]
        _command: AirgapCommands,
    }
    let takes = |line: &str| <Airgap as clap::Parser>::try_parse_from(line.split(' ')).is_ok();
    assert!(takes("airgap init-root --name lp-1 --dir roots --next"));
    assert!(takes("airgap sign --in request.json --out response.json"));
    assert!(takes("airgap session --dir stick --new lp-1") && takes("airgap session --dir stick"));
    assert!(takes("airgap root-pub --dir stick --party lp-1::1220") && takes("airgap root-pub --dir stick"));
    assert!(takes("airgap ledger-key --network devnet") && takes("airgap ledger-key --network mainnet"));
    for line in [
        "airgap session --new lp-1",
        "airgap session --dir stick --root root.txt",
        "airgap root-pub --dir stick --root root.txt",
        "airgap init-root --dir roots",
        "airgap init-root --name lp-1 --from-sheet",
        "airgap sign --in request.json --root root.txt --out response.json",
        "airgap sign --in request.json --next-root root.txt --out response.json",
        "airgap print-sheet",
        "airgap ledger-key",
        "airgap ledger-key --network Devnet",
        "airgap ledger-key --network devnet --root root.txt",
        "airgap ledger-key --network devnet --out ledger.txt",
    ] {
        assert!(!takes(line), "{line}");
    }
}

#[tokio::test]
async fn without_a_terminal_no_key_is_made_or_used() {
    let dir = folder("no-terminal");
    let board = Board::default();
    let mut out = Vec::new();
    let refused = init_root(&dir, "lp-1", false, &Scripted::none(), &board, &mut out).await;
    assert!(refused.unwrap_err().to_string().contains("never read from a file or a pipe"));
    assert!(out.is_empty() && board.puts().is_empty() && !dir.exists());

    let (_, request) = sample::verified_op_rotation("lp-1").unwrap();
    fs::create_dir_all(&dir).unwrap();
    let (request_path, _) = write_request(&dir, &request);
    let response = dir.join("response.json");
    let refused = sign(&request_path, &response, &Scripted::none(), &board, &mut Vec::new()).await;
    assert!(refused.unwrap_err().to_string().contains("no terminal to confirm on"));
    assert!(!response.exists());
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_new_file_is_linked_in_whole_and_never_over_another() {
    let dir = folder("write");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("file");
    write_new(&path, b"first").unwrap();
    let err = write_new(&path, b"second").unwrap_err().to_string();
    assert!(err.contains("never replaced"), "{err}");
    assert_eq!(fs::read(&path).unwrap(), b"first");
    assert_eq!(files_in(&dir), ["file"], "no copy is left beside it");
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn without_hard_links_a_new_file_is_still_whole_and_never_over_another() {
    let dir = folder("write-stick");
    fs::create_dir_all(&dir).unwrap();
    for (name, kind) in [("fat", ErrorKind::Unsupported), ("vfat", ErrorKind::PermissionDenied)] {
        let path = dir.join(name);
        let write = |bytes: &[u8]| {
            let refused = |temp: &Path, _: &Path| {
                assert!(temp.file_name().unwrap().to_str().unwrap().starts_with('.'));
                assert_eq!(fs::read(temp).unwrap(), bytes, "whole before it gets its name");
                Err(kind.into())
            };
            write_new_linked_by(refused, &path, bytes)
        };
        write(b"first").unwrap();
        let err = write(b"second").unwrap_err().to_string();
        assert!(err.contains("never replaced"), "{err}");
        assert_eq!(fs::read(&path).unwrap(), b"first");
    }
    assert_eq!(files_in(&dir), ["fat", "vfat"], "no copy is left beside them");
    fs::remove_dir_all(&dir).unwrap();
}

/// `/dev/null` takes `fsync` but not the full flush, as some file systems; a pipe takes neither.
#[cfg(target_os = "macos")]
#[test]
fn a_file_is_synced_where_the_full_flush_is_missing() {
    let null = fs::File::open("/dev/null").unwrap();
    assert!(null.sync_all().is_err());
    synced(&null).unwrap();
    let (pipe, _other_end) = std::io::pipe().unwrap();
    assert!(synced(&fs::File::from(std::os::fd::OwnedFd::from(pipe))).is_err());
}

#[tokio::test]
async fn only_the_request_s_root_key_signs_and_a_damaged_one_is_asked_for_again() {
    let dir = folder("sign-key");
    let (_, request) = sample::verified_op_rotation("lp-1").unwrap();
    let (phrase, key, other) = ("sign serial 2", sample_key(false), sample_key(true));
    let prompt = format!("Paste '{}' from the password manager (hidden): ", entry_of("lp-1", &public_of(&key)));
    let short = key[1..].to_string();
    let mut flipped = key.clone();
    flipped.replace_range(100..102, "00");

    let padded = format!(" \t{} ", key.to_uppercase());
    let pasted = [short.clone(), flipped.clone(), padded].map(Does::PastesOther);
    let does = std::iter::once(Does::Types(phrase)).chain(pasted).collect();
    let (result, response, _, shown) = sign_answering(&dir, &request, does).await;
    result.unwrap();
    assert!(response.exists());
    assert_eq!(shown.matches(&prompt).count(), 3, "{shown}");
    assert!(shown.contains("Not taken: a root key is 176 hex digits."), "{shown}");
    assert!(shown.contains("checksum does not match."), "{shown}");
    assert!(shown.find("Type 'sign serial 2'") < shown.find(&prompt), "the summary and the phrase come before the key");

    for wrong in [&short, &flipped, &other] {
        let pasted = [wrong, wrong, wrong, &key].map(|key| Does::PastesOther(key.clone()));
        let does = std::iter::once(Does::Types(phrase)).chain(pasted).collect();
        let (result, response, _, shown) = sign_answering(&dir, &request, does).await;
        assert!(result.unwrap_err().to_string().contains("not pasted in 3 tries"));
        assert!(!response.exists());
        assert_eq!(shown.contains("this is another root key"), wrong == &other, "{shown}");
    }

    let (result, response, _, _) = sign_answering(&dir, &request, vec![Does::Types(phrase)]).await;
    assert!(result.unwrap_err().to_string().contains("nothing was entered within"));
    assert!(!response.exists());
    fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn an_op_rotation_is_signed_once_its_serial_is_typed() {
    let dir = folder("sign-op");
    let (record, request) = sample::verified_op_rotation("lp-1").unwrap();
    let (result, response_path, json, shown) = sign_with(&dir, &request, false, "sign serial 2").await;
    let sha256 = result.unwrap();
    assert!(shown.contains("kind:        op_rotation"), "{shown}");
    assert!(shown.contains("founding:    this root key founded the party\n"), "{shown}");
    assert!(shown.contains("Type 'sign serial 2'"), "{shown}");
    assert!(shown.contains(&sha256));
    assert_eq!(document_sha256(&fs::read(&response_path).unwrap()), sha256);

    let response = read_response(&response_path);
    assert_eq!(response.signatures.len(), 2);
    let parsed = ceremony::check_response(&json, &response).unwrap();
    ceremony::check_against_record(&parsed, &record).unwrap();
    let closed = ceremony::close(&record, &json, &response).unwrap();
    closed.check_chain().unwrap();
    fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn the_owner_s_keys_are_shown_whole_and_signed_once_their_number_is_typed() {
    let dir = folder("sign-owner-keys");
    let (record, request) = sample::owner_keys("lp-1", &["alice", "bob"]).unwrap();
    let (result, response, _, _) = sign_with(&dir.join("serial"), &request, false, "sign serial 1").await;
    assert!(result.unwrap_err().to_string().contains("not confirmed"));
    assert!(!response.exists());

    let (result, response_path, json, shown) = sign_with(&dir, &request, false, "sign owner keys 1").await;
    result.unwrap();
    assert!(shown.contains("kind:        owner_keys") && shown.contains("Type 'sign owner keys 1'"), "{shown}");
    assert!(shown.contains(&record.party_id) && shown.contains("owner keys:  number 1;"), "{shown}");
    let groups: Vec<&str> = shown.lines().filter(|l| l.starts_with("    ")).map(str::trim).collect();
    assert_eq!(groups.len(), 2, "{shown}");
    let statement = ceremony::owner_keys_of(&request).unwrap().unwrap();
    for (line, key) in groups.iter().zip(&statement.keys) {
        let parts: Vec<&str> = line.split(' ').collect();
        assert!(parts.len() == 8 && parts.iter().all(|part| part.len() == 8), "{line}");
        assert_eq!(parts.concat(), hex::encode(key));
    }

    let closed = ceremony::close(&record, &json, &read_response(&response_path)).unwrap();
    assert_eq!(closed.confirmed_owner_keys().unwrap(), Some(statement));
    fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn the_summary_says_when_the_roots_are_not_the_party_s_first_ones() {
    let dir = folder("sign-rotated");
    let mut record = sample::composite_record("lp-1").unwrap();
    record.root_keys.current = sample::root_pair(sample::NEXT_ROOT_P384_SEED, sample::NEXT_ROOT_MLDSA65_SEED).unwrap();
    let keys = [sample::owner_key("alice")].into();
    let request = ceremony::owner_keys_request(&record, &keys, 1_800_000_100).unwrap();
    let does = vec![Does::Types("sign owner keys 1"), Does::PastesOther(sample_key(true))];
    let (result, response, _, shown) = sign_answering(&dir, &request, does).await;
    result.unwrap();
    assert!(response.exists());
    let line = "founding:    the party's roots were rotated since, or this is another party's key\n";
    assert!(shown.contains(line), "{shown}");
    fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn a_recovery_s_first_stage_is_signed_by_the_roots_alone() {
    let dir = folder("sign-recovery");
    let (record, request) = sample::op_recovery("lp-1").unwrap();
    let (result, response_path, json, shown) = sign_with(&dir, &request, false, "sign serial 2").await;
    result.unwrap();
    assert!(
        shown.contains("recovery:    new op keys at hosting serial 2; the current op keys take no part"),
        "{shown}"
    );
    assert!(shown.contains("hosts:       not in this request;") && !shown.contains("threshold"), "{shown}");
    let response = read_response(&response_path);
    assert_eq!(response.signatures.len(), 1);
    ceremony::check_held(&record, &json, &response).unwrap();
    assert!(ceremony::close(&record, &json, &response).is_err(), "the first stage is held");

    let (record, request) = sample::verified_op_recovery_change("lp-1").unwrap();
    let (result, response_path, json, shown) = sign_with(&dir.join("change"), &request, false, "sign serial 2").await;
    result.unwrap();
    assert!(shown.contains("recovery:    the change to the new op keys") && shown.contains("; threshold 1"), "{shown}");
    let closed = ceremony::close(&record, &json, &read_response(&response_path)).unwrap();
    closed.check_chain().unwrap();
    fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn nothing_is_written_unless_the_request_and_phrase_hold() {
    let dir = folder("sign-refused");
    let (_, request) = sample::verified_op_rotation("lp-1").unwrap();

    let (result, response, _, shown) = sign_with(&dir, &request, false, "sign serial 3").await;
    assert!(result.unwrap_err().to_string().contains("not confirmed"));
    assert!(!response.exists());
    assert!(!shown.contains("from the password manager"), "refused before the key is asked for");

    let mut tampered = request.clone();
    tampered.new_ptp_serial = Some(3);
    let (result, response, _, shown) = sign_with(&dir.join("t"), &tampered, false, "sign serial 3").await;
    assert!(result.is_err());
    assert!(!response.exists());
    assert!(!shown.contains("Type '"), "refused before the prompt");

    let mut other_roots = request.clone();
    other_roots.keys.root = sample::root_pair(sample::NEXT_ROOT_P384_SEED, sample::NEXT_ROOT_MLDSA65_SEED).unwrap();
    let (result, response, _, _) = sign_with(&dir.join("r"), &other_roots, false, "sign serial 2").await;
    assert!(result.is_err());
    assert!(!response.exists());
    fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn a_root_rotation_is_signed_by_both_pairs() {
    let dir = folder("sign-root");
    let (record, request) = sample::verified_root_rotation("lp-1").unwrap();
    let (key, next) = (sample_key(false), sample_key(true));
    let entries = [&key, &next].map(|key| entry_of("lp-1", &public_of(key)));
    for tries in [0, KEY_TRIES] {
        let mut does = vec![Does::Types("sign serial 2")];
        does.extend((0..=tries).map(|_| Does::PastesOther(key.clone())));
        let (result, response, _, shown) = sign_answering(&dir.join("one"), &request, does).await;
        assert!(result.is_err() && !response.exists());
        let [first, second] = entries.each_ref().map(|entry| shown.find(&format!("Paste '{entry}'")).unwrap());
        assert!(first < second, "{shown}");
    }

    let (result, response_path, json, _) = sign_with(&dir.join("both"), &request, true, "sign serial 2").await;
    result.unwrap();
    let response = read_response(&response_path);
    let closed = ceremony::close(&record, &json, &response).unwrap();
    closed.check_chain().unwrap();

    let cert = closed.op_cert.clone().unwrap();
    let bundle = OpCertBundle {
        op_cert_canonical_b64: cert.canonical_b64,
        op_cert_sig_b64: cert.root_signature_b64,
        root_links: closed
            .root_links
            .iter()
            .map(|link| agent_logic::signer::session::PersistedRootLink {
                link_canonical_b64: link.canonical_b64.clone(),
                old_root_sig_b64: link.old_root_signature_b64.clone(),
                new_root_sig_b64: link.new_root_signature_b64.clone(),
            })
            .collect(),
    };
    let bundle_path = dir.join("op-cert.json");
    fs::write(&bundle_path, serde_json::to_vec(&bundle).unwrap()).unwrap();
    let next_pub = dir.join("next-root-pub.json");
    fs::write(&next_pub, serde_json::to_vec(&public_of(&next)).unwrap()).unwrap();
    let mut out = Vec::new();
    verify_bundle(&bundle_path, Some(&next_pub), &mut out).unwrap();
    assert!(text(&out).contains("root links: 1"), "{}", text(&out));
    fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn a_bundle_must_be_signed_by_the_named_roots() {
    let dir = folder("bundle");
    let record: PartyRecord = sample::composite_record("lp-1").unwrap();
    let cert = record.op_cert.clone().unwrap();
    let bundle = OpCertBundle {
        op_cert_canonical_b64: cert.canonical_b64,
        op_cert_sig_b64: cert.root_signature_b64,
        root_links: Vec::new(),
    };
    fs::create_dir_all(&dir).unwrap();
    let bundle_path = dir.join("op-cert.json");
    fs::write(&bundle_path, serde_json::to_vec(&bundle).unwrap()).unwrap();
    let current_pub = dir.join("root-pub.json");
    let next_pub = dir.join("next-root-pub.json");
    fs::write(&current_pub, serde_json::to_vec(&public_of(&sample_key(false))).unwrap()).unwrap();
    fs::write(&next_pub, serde_json::to_vec(&public_of(&sample_key(true))).unwrap()).unwrap();

    verify_bundle(&bundle_path, None, &mut Vec::new()).unwrap();
    verify_bundle(&bundle_path, Some(&current_pub), &mut Vec::new()).unwrap();
    let other = verify_bundle(&bundle_path, Some(&next_pub), &mut Vec::new());
    assert!(other.unwrap_err().to_string().contains("other roots"));

    let mut forged = bundle.clone();
    forged.op_cert_sig_b64 = STANDARD.encode(sample::root_canonical_signature(b"another canonical").unwrap());
    fs::write(&bundle_path, serde_json::to_vec(&forged).unwrap()).unwrap();
    assert!(verify_bundle(&bundle_path, None, &mut Vec::new()).is_err());
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn the_second_check_refuses_a_signature_over_other_bytes() {
    let scalar = test_keys::p384::scalar("cloud_agent.ceremony.airgap_root_p384");
    let seed = test_keys::mldsa65::seed("cloud_agent.ceremony.airgap_root_mldsa65");
    let record = root_seed::assemble(&scalar, &seed).unwrap();
    let root = RootSeed::open(&record).unwrap();
    let (p384, mldsa65) = root.sign(b"signed bytes").unwrap();
    cross_check(&root, b"signed bytes", &p384, &mldsa65).unwrap();
    assert!(cross_check(&root, b"other bytes", &p384, &mldsa65).is_err());
}

#[test]
fn the_summary_shows_when_the_entry_is_due_and_warns_when_late() {
    use signing_gate::record::CeremonyKind;
    let record = sample::composite_record("lp-1").unwrap();
    let made: u64 = 1_800_000_000;
    let (entry, _) = crate::ceremony::test_support::first_entry(&record, made as i64);
    let mut request = sample::ceremony_request(&record, CeremonyKind::Genesis);
    request.control_entry_b64 = Some(STANDARD.encode(&entry));

    let mut out = Vec::new();
    write_entry_due(&request, made, &mut out).unwrap();
    let shown = text(&out);
    assert!(shown.contains("at the rpc by 2027-01-16T08:00:00Z"), "{shown}");
    assert!(!shown.contains("Warning"), "{shown}");

    let mut out = Vec::new();
    write_entry_due(&request, made + 86_400 - 599, &mut out).unwrap();
    assert!(text(&out).contains("Warning"), "{}", text(&out));

    request.control_entry_b64 = None;
    let mut out = Vec::new();
    write_entry_due(&request, made, &mut out).unwrap();
    assert!(out.is_empty());
}

#[tokio::test]
async fn a_genesis_shows_its_owner_and_controllers_and_is_signed_once_its_owner_is_typed() {
    let dir = folder("sign-genesis");
    let (_, request) = sample::genesis("lp-1", 1_800_000_000).unwrap();
    let (result, _, _, _) = sign_with(&dir.join("serial"), &request, false, "sign serial 1").await;
    assert!(result.is_err(), "a genesis is confirmed by its owner, not a serial");
    let (result, _, _, shown) = sign_with(&dir.join("owner"), &request, false, "sign owner 42").await;
    result.unwrap();
    assert!(shown.contains("Type 'sign owner 42'"), "{shown}");
    assert!(shown.contains("entry:       link #1, made 2027-01-15T08:00:00Z"), "{shown}");
    assert!(shown.contains("owner:       account 42"), "{shown}");
    assert!(shown.contains("controller:  Controller ("), "{shown}");
    assert!(shown.contains("may policy"), "{shown}");
    assert!(shown.contains("no transaction here lists them"), "{shown}");
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_hosting_change_shows_the_hosts_before_and_after_it_in_safe_text() {
    use signing_gate::record::CeremonyKind;
    let (_, mut request) = sample::verified_hosting("lp-1", CeremonyKind::HostingRemove).unwrap();
    let mut out = Vec::new();
    summarize(&request, "sha", &ceremony::signables(&request).unwrap(), &mut out).unwrap();
    let shown = text(&out);
    assert!(
        shown.contains("hosts now:   PAR::silvana::1220aaaa (confirms), PAR::other::1220bbbb (confirms); threshold 1"),
        "{shown}"
    );
    assert!(shown.contains("hosts after: PAR::silvana::1220aaaa (confirms); threshold 1"), "{shown}");

    request.hosting.hosts[0].participant_uid = "PAR::\u{1b}[2Jx::1220aaaa".into();
    let mut out = Vec::new();
    summarize(&request, "sha", &[], &mut out).unwrap();
    let shown = text(&out);
    assert!(!shown.contains('\u{1b}') && shown.contains("PAR::?[2Jx::1220aaaa"), "{shown}");
}
