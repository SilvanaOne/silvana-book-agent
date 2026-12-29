//! A session with one root key: the folder stands for a stick that is carried away and back.

use std::collections::BTreeSet;

use tokio::time::Instant;

use super::super::session::{SESSION_LIMIT, Session};
use super::*;

const NOTHING: &str = "";

/// A folder for a stick, and the place beside it where it lies while it is out.
struct Stick {
    dir: PathBuf,
    out: PathBuf,
}

impl Stick {
    fn new(name: &str) -> Arc<Self> {
        let (dir, out) = (folder(name), folder(&format!("{name}-out")));
        fs::create_dir_all(&dir).unwrap();
        Arc::new(Self { dir, out })
    }

    fn put(&self, name: &str, request: &CeremonyRequest) {
        fs::write(self.dir.join(name), serde_json::to_vec(request).unwrap()).unwrap();
    }

    /// The person does this with the stick.
    fn does(self: &Arc<Self>, act: impl Fn(&Self) + Send + Sync + 'static) -> Does {
        let stick = self.clone();
        Does::Meanwhile(Arc::new(move || act(&stick)))
    }

    fn pulled_out(self: &Arc<Self>) -> Does {
        self.does(|stick| fs::rename(&stick.dir, &stick.out).unwrap())
    }

    fn put_back(self: &Arc<Self>) -> Does {
        self.does(|stick| fs::rename(&stick.out, &stick.dir).unwrap())
    }

    /// Fails unless `response-<rest>` holds every signature that `request-<rest>` needs.
    fn assert_answered(&self, rest: &str) {
        let request = fs::read(self.dir.join(format!("request-{rest}"))).unwrap();
        ceremony::check_response(&request, &read_response(&self.dir.join(format!("response-{rest}")))).unwrap();
    }

    fn holds(&self, name: &str) -> bool {
        self.dir.join(name).exists()
    }

    /// A session here with a person who does all of this; returns what it showed.
    async fn session(&self, new: Option<&str>, does: Vec<Does>) -> (Result<()>, String) {
        let (board, mut out) = (Board::default(), Vec::new());
        let person = Person::new(&board, does);
        let ended = super::super::session(&self.dir, new, &person, &board, &mut out).await;
        assert!(lock(&person.does).is_empty(), "something was not done: {}", text(&out));
        assert_eq!(board.held(), "", "the clipboard is empty at the end");
        let shown = text(&out);
        let keys = [sample_key(false), sample_key(true)];
        for key in keys.iter().chain(board.puts().iter().filter(|put| !put.is_empty())) {
            assert_holds_none_of(&shown, key);
        }
        (ended, shown)
    }

    fn remove(&self) {
        fs::remove_dir_all(&self.dir).unwrap();
    }
}

fn pastes() -> Does {
    Does::PastesOther(sample_key(false))
}

fn first_stage() -> CeremonyRequest {
    sample::op_recovery("lp-1").unwrap().1
}

/// A request for the owner's keys of a sample record changed by `change`.
fn owner_keys_with(change: impl FnOnce(&mut PartyRecord)) -> CeremonyRequest {
    let mut record = sample::composite_record("lp-1").unwrap();
    change(&mut record);
    ceremony::owner_keys_request(&record, &[sample::owner_key("alice")].into(), 1_800_000_100).unwrap()
}

#[tokio::test(start_paused = true)]
async fn one_paste_signs_each_request_that_comes_to_the_folder() {
    let stick = Stick::new("session");
    stick.put("request-1-keys.json", &first_stage());
    let (ended, shown) = stick
        .session(
            None,
            vec![
                pastes(),
                Does::Types("sign serial 2"),
                stick.pulled_out(),
                Does::Idles(Duration::from_secs(600)),
                stick.put_back(),
                stick.does(|stick| {
                    stick.put("request-3-owners.json", &owner_keys_with(|_| {}));
                    stick.put("request-2-change.json", &sample::verified_op_recovery_change("lp-1").unwrap().1);
                }),
                Does::Types("sign serial 2"),
                Does::Types("sign owner keys 1"),
                Does::Idles(Duration::from_secs(3)),
                Does::Types(NOTHING),
            ],
        )
        .await;
    ended.unwrap();
    for rest in ["1-keys.json", "2-change.json", "3-owners.json"] {
        stick.assert_answered(rest);
    }
    let public: RootPub = serde_json::from_slice(&fs::read(stick.dir.join(ROOT_PUB_FILE)).unwrap()).unwrap();
    assert_eq!(public, public_of(&sample_key(false)));
    assert_eq!(files_in(&stick.dir).len(), 7, "no copy is left: {:?}", files_in(&stick.dir));

    let entry = entry_of("lp-1", &public);
    assert_eq!(shown.matches(&format!("Paste '{entry}' from the password manager (hidden): ")).count(), 1, "{shown}");
    assert_eq!(shown.matches("Paste").count(), 1, "{shown}");
    assert_eq!(shown.matches("Type 'sign").count(), 3, "each request once: {shown}");
    assert_eq!(shown.matches("founding:    this root key founded the party").count(), 3, "{shown}");
    assert_eq!(shown.matches("may be carried back now").count(), 2, "after each round: {shown}");
    let steps = ["response-1-keys.json", "carried back", "response-2-change.json", "response-3-owners.json", "The session has ended"];
    let at: Vec<usize> = steps.iter().map(|step| shown.find(step).unwrap()).collect();
    assert!(at.is_sorted(), "{shown}");
    stick.remove();
}

#[tokio::test(start_paused = true)]
async fn answered_requests_and_other_files_are_left_alone() {
    let stick = Stick::new("session-files");
    for name in [".request-1.json", "._request-1.json", "request-1.json.txt", "a-request-1.json", "request-2.json"] {
        stick.put(name, &first_stage());
    }
    fs::write(stick.dir.join("response-2.json"), "an answer").unwrap();
    let mut large = serde_json::to_vec(&first_stage()).unwrap();
    large.resize((1 << 20) + 1, b' ');
    fs::write(stick.dir.join("request-3.json"), &large).unwrap();
    large.pop();
    fs::write(stick.dir.join("request-4.json"), &large).unwrap();

    let (ended, shown) =
        stick.session(None, vec![pastes(), Does::Types("sign serial 2"), Does::Types(NOTHING)]).await;
    ended.unwrap();
    stick.assert_answered("4.json");
    let answers: Vec<String> = files_in(&stick.dir).into_iter().filter(|name| name.contains("response")).collect();
    assert_eq!(answers, ["response-2.json", "response-4.json"], "{shown}");
    assert_eq!(fs::read(stick.dir.join("response-2.json")).unwrap(), b"an answer");
    stick.remove();
}

#[tokio::test(start_paused = true)]
async fn what_is_not_this_session_s_is_refused_once_and_the_session_goes_on() {
    let stick = Stick::new("session-others");
    stick.put("request-1.json", &first_stage());
    let (_, mut changed) = sample::verified_op_rotation("lp-1").unwrap();
    changed.new_ptp_serial = Some(3);
    let next_roots = || sample::root_pair(sample::NEXT_ROOT_P384_SEED, sample::NEXT_ROOT_MLDSA65_SEED).unwrap();
    let others = [
        ("request-2.json", sample::op_recovery("lp-2").unwrap().1, "it is for lp-2::"),
        ("request-3.json", owner_keys_with(|record| record.network = "mainnet".into()), "it is for mainnet"),
        ("request-4.json", owner_keys_with(|record| record.root_keys.current = next_roots()), "for another root key"),
        ("request-5.json", sample::verified_root_rotation("lp-1").unwrap().1, "needs a second root key"),
        ("request-6.json", changed, "No answer to request-6.json"),
    ];
    let put = others.clone();
    let half = |stick: &Stick| {
        let whole = serde_json::to_vec(&owner_keys_with(|_| {})).unwrap();
        fs::write(stick.dir.join("request-8.json"), &whole[..whole.len() / 2]).unwrap();
    };
    let (ended, shown) = stick
        .session(
            None,
            vec![
                pastes(),
                Does::Types("sign serial 2"),
                stick.does(move |stick| put.iter().for_each(|(name, request, _)| stick.put(name, request))),
                Does::Idles(Duration::from_secs(5)),
                stick.does(|stick| fs::write(stick.dir.join("request-7.json"), r#"{"\u001b[2J": 1}"#).unwrap()),
                stick.does(half),
                stick.does(|stick| stick.put("request-8.json", &owner_keys_with(|_| {}))),
                Does::Types("sign owner keys 1"),
                Does::Types(NOTHING),
            ],
        )
        .await;
    ended.unwrap();
    for (name, _, why) in &others {
        assert!(shown.contains(&format!("No answer to {name}: ")) && shown.contains(why), "{name}: {shown}");
        assert!(!stick.holds(&name.replace("request", "response")));
    }
    assert_eq!(shown.matches("No answer to").count(), 7, "each is refused once, also the half of one: {shown}");
    assert_eq!(shown.matches("No answer to request-8.json").count(), 1, "{shown}");
    assert_eq!(shown.matches("Type 'sign").count(), 2, "refused before the phrase: {shown}");
    assert!(!stick.holds("response-7.json"));
    assert!(shown.contains("?[2J") && !shown.contains('\u{1b}'), "{shown}");
    stick.assert_answered("1.json");
    stick.assert_answered("8.json");
    stick.remove();
}

#[tokio::test(start_paused = true)]
async fn enter_at_a_phrase_answers_it_and_an_unsigned_request_is_asked_again_when_the_stick_returns() {
    let stick = Stick::new("session-phrase");
    stick.put("request-1.json", &first_stage());
    let (ended, shown) = stick
        .session(
            None,
            vec![
                pastes(),
                Does::Types(NOTHING),
                Does::Types("sign serial 3"),
                Does::Types(NOTHING),
                Does::Types("sign serial 2"),
                stick.does(|stick| assert!(!stick.holds("response-1.json"), "a phrase typed too late signs nothing")),
                stick.pulled_out(),
                stick.put_back(),
                Does::Types(NOTHING),
                Does::Types("sign serial 2"),
                Does::Types(NOTHING),
            ],
        )
        .await;
    ended.unwrap();
    assert_eq!(shown.matches("not confirmed").count(), 4, "{shown}");
    assert_eq!(shown.matches("No answer to request-1.json: not confirmed").count(), 1, "{shown}");
    assert_eq!(shown.matches("take the stick out and put it back").count(), 1, "{shown}");
    assert!(shown.contains("Nothing is asked now. Press Enter alone"), "{shown}");
    stick.assert_answered("1.json");
    stick.remove();
}

#[tokio::test(start_paused = true)]
async fn a_stick_pulled_out_before_the_answer_is_written_gets_it_once_it_is_back() {
    let stick = Stick::new("session-pulled");
    stick.put("request-1.json", &first_stage());
    let (ended, shown) = stick
        .session(
            None,
            vec![
                pastes(),
                stick.pulled_out(),
                Does::Types("sign serial 2"),
                Does::Idles(Duration::from_secs(5)),
                stick.put_back(),
                Does::Types("sign serial 2"),
                Does::Types(NOTHING),
            ],
        )
        .await;
    ended.unwrap();
    assert_eq!(shown.matches("No answer to request-1.json").count(), 1, "{shown}");
    stick.assert_answered("1.json");
    stick.remove();
}

#[tokio::test(start_paused = true)]
async fn four_hours_after_the_paste_a_session_ends_also_at_a_phrase() {
    let stick = Stick::new("session-limit");
    assert_eq!(SESSION_LIMIT, Duration::from_secs(14_400));
    let late = |answer: Does| {
        let comes = stick.does(|stick| stick.put("request-1.json", &first_stage()));
        vec![pastes(), Does::Idles(SESSION_LIMIT.saturating_sub(Duration::from_secs(10))), comes, answer]
    };
    for (answer, signed) in [(Does::NeverAnswers, false), (Does::Types("sign serial 2"), true)] {
        let _ = fs::remove_file(stick.dir.join("request-1.json"));
        let started = Instant::now();
        let (ended, shown) = stick.session(None, late(answer)).await;
        ended.unwrap();
        let took = started.elapsed();
        assert!(took >= SESSION_LIMIT && took < SESSION_LIMIT + LOOK_EVERY * 2, "{took:?}");
        assert!(shown.contains("The time for this session is over.\nThe session has ended"), "{shown}");
        assert!(shown.contains("Type 'sign serial 2'"), "{shown}");
        assert_eq!(stick.holds("response-1.json"), signed);
    }
    stick.remove();
}

#[tokio::test(start_paused = true)]
async fn the_time_that_the_machine_slept_counts() {
    let stick = Stick::new("session-slept");
    stick.put("request-1.json", &first_stage());
    let sleeps = || stick.does(|_| std::thread::sleep(Duration::from_secs(2)));
    for (lasts, does, asked, signed) in [
        (0, vec![], false, false),
        (2, vec![sleeps(), Does::Types("sign serial 2")], true, false),
        (3_600, vec![Does::Types("sign serial 2"), Does::Types(NOTHING)], true, true),
    ] {
        let (board, mut out) = (Board::default(), Vec::new());
        let person = Person::new(&board, does);
        let session = Session {
            dir: &stick.dir,
            root: RootSeed::open(&root_seed::record_from_hex(&sample_key(false)).unwrap()).unwrap(),
            ends: agent_logic::clock::now_secs() + lasts,
            party: None,
            network: None,
            left: BTreeSet::new(),
            written: false,
        };
        session.run(&person, &mut out).await.unwrap();
        assert_eq!(text(&out).contains("Type 'sign serial 2'"), asked);
        assert_eq!(text(&out).contains("The time for this session is over."), !signed);
        assert_eq!(stick.holds("response-1.json"), signed);
    }
    stick.remove();
}

#[tokio::test(start_paused = true)]
async fn a_new_key_signs_for_its_own_party_from_the_start() {
    let stick = Stick::new("session-new");
    let of_this_key = |hint: &'static str, name: &'static str| {
        stick.does(move |stick| {
            let stored = fs::read(stick.dir.join(ROOT_PUB_FILE)).unwrap();
            let public: RootPub = serde_json::from_slice(&stored).unwrap();
            let request = owner_keys_with(|record| {
                record.party_id = format!("{hint}::{}", public.namespace);
                record.root_keys.current.p384_spki = public.p384_spki;
                record.root_keys.current.mldsa65_spki = public.mldsa65_spki;
            });
            stick.put(name, &request);
        })
    };
    let (ended, shown) = stick
        .session(
            Some("lp-7"),
            vec![
                Does::Types("yes"),
                Does::Saves,
                Does::Pastes,
                stick.does(|stick| assert_eq!(files_in(&stick.dir), [ROOT_PUB_FILE])),
                of_this_key("lp-8", "request-1.json"),
                of_this_key("lp-7", "request-2.json"),
                Does::Types("sign owner keys 1"),
                Does::Types(NOTHING),
            ],
        )
        .await;
    ended.unwrap();
    assert!(shown.contains("No answer to request-1.json: it is for lp-8::"), "{shown}");
    assert!(!stick.holds("response-1.json"));
    stick.assert_answered("2.json");
    let first = shown.find("may be carried back now").unwrap();
    assert!(first < shown.find("request-1.json").unwrap(), "the public file is to be carried first: {shown}");

    let before = fs::read(stick.dir.join(ROOT_PUB_FILE)).unwrap();
    let (again, shown) = stick.session(Some("lp-7"), vec![]).await;
    let refused = format!("{:#}", again.unwrap_err());
    assert!(refused.contains("leave out --new") && refused.contains("never replaced") && shown.is_empty(), "{refused}");
    assert_eq!(fs::read(stick.dir.join(ROOT_PUB_FILE)).unwrap(), before);
    stick.remove();
    for new in [Some("lp-7"), None] {
        let (absent, shown) = stick.session(new, vec![]).await;
        assert!(absent.unwrap_err().to_string().contains("is the stick in?") && shown.is_empty());
        assert!(!stick.dir.exists(), "a stick that is not in is not made up");
    }
}

#[tokio::test(start_paused = true)]
async fn a_saved_key_whose_public_file_cannot_be_written_is_still_good() {
    let stick = Stick::new("session-new-pulled");
    let does = vec![Does::Types("yes"), Does::Saves, stick.pulled_out(), Does::Pastes];
    let (ended, shown) = stick.session(Some("lp-7"), does).await;
    let refused = format!("{:#}", ended.unwrap_err());
    let entry = shown.lines().find_map(|line| line.strip_prefix("  lp-7 root key ")).unwrap();
    assert!(refused.contains(&format!("saved as 'lp-7 root key {entry}' and is good")), "{refused}");
    assert!(refused.contains("airgap root-pub") && !refused.contains(VOID_KEY), "{refused}");
    fs::remove_dir_all(&stick.out).unwrap();
}

#[tokio::test(start_paused = true)]
async fn the_prompt_names_the_entry_as_far_as_the_folder_tells() {
    let stick = Stick::new("session-entry");
    let start = public_of(&sample_key(false)).namespace[..12].to_string();
    let other = || Does::PastesOther(sample_key(true));
    let prompt = |entry: &str| format!("Paste {entry} from the password manager (hidden): ");

    let (ended, shown) = stick.session(None, vec![pastes(), Does::Types(NOTHING)]).await;
    ended.unwrap();
    assert!(shown.contains(&prompt("the root key's entry")), "{shown}");

    let (ended, shown) = stick.session(None, vec![other(), pastes(), Does::Types(NOTHING)]).await;
    ended.unwrap();
    assert_eq!(shown.matches(&prompt(&format!("'... root key {start}'"))).count(), 2, "{shown}");

    let stored = fs::read(stick.dir.join(ROOT_PUB_FILE)).unwrap();
    let (ended, shown) = stick.session(None, vec![other(), other(), other()]).await;
    let refused = format!("{:#}", ended.unwrap_err());
    assert!(refused.contains("not pasted in 3 tries") && refused.contains("move that file away"), "{refused}");
    assert_eq!(shown.matches("this is another root key").count(), 3, "{shown}");
    assert_eq!(fs::read(stick.dir.join(ROOT_PUB_FILE)).unwrap(), stored);

    let mut damaged: RootPub = serde_json::from_slice(&stored).unwrap();
    damaged.namespace = public_of(&sample_key(true)).namespace;
    fs::write(stick.dir.join(ROOT_PUB_FILE), serde_json::to_vec(&damaged).unwrap()).unwrap();
    let (ended, _) = stick.session(None, vec![pastes()]).await;
    assert!(ended.unwrap_err().to_string().contains("or damaged"));

    fs::remove_file(stick.dir.join(ROOT_PUB_FILE)).unwrap();
    stick.put("request-1.json", &first_stage());
    let (ended, shown) = stick.session(None, vec![other(), other(), other()]).await;
    assert!(!format!("{:#}", ended.unwrap_err()).contains("move that file away") && !stick.holds(ROOT_PUB_FILE));
    assert_eq!(shown.matches(&prompt(&format!("'lp-1 root key {start}'"))).count(), 3, "{shown}");
    stick.remove();
}

#[tokio::test]
async fn the_public_file_of_a_pasted_key_is_written_and_its_party_told() {
    let stick = Stick::new("root-pub");
    let public = public_of(&sample_key(false));
    let party = |namespace: &str| format!("lp-1::{namespace}");
    let run = async |party: Option<&str>, key: Option<bool>| {
        let (board, mut out) = (Board::default(), Vec::new());
        let person = Person::new(&board, key.map(|next| Does::PastesOther(sample_key(next))));
        let made = root_pub(&stick.dir, party, &person, &board, &mut out).await;
        assert_eq!(board.held(), "");
        assert_holds_none_of(&text(&out), &sample_key(false));
        (made, text(&out))
    };

    let (refused, shown) = run(Some("lp-1"), None).await;
    assert!(refused.unwrap_err().to_string().contains("whole party id") && shown.is_empty());

    let (made, shown) = run(Some(&party(&public.namespace)), Some(false)).await;
    assert_eq!(made.unwrap(), public);
    assert!(shown.contains(&public.p384_fingerprint) && shown.contains(&public.mldsa65_fingerprint), "{shown}");
    assert!(shown.contains(&format!("root key {}\n", &public.namespace[..12])), "{shown}");
    assert!(shown.contains("this root key founded the party"), "{shown}");
    let stored = fs::read(stick.dir.join(ROOT_PUB_FILE)).unwrap();
    assert_eq!(serde_json::from_slice::<RootPub>(&stored).unwrap(), public);

    let other = party(&public_of(&sample_key(true)).namespace);
    let (made, shown) = run(Some(&other), Some(false)).await;
    made.unwrap();
    assert!(shown.contains("were rotated since, or this is another party's key"), "{shown}");
    assert!(!shown.contains("Wrote"), "it is there already: {shown}");

    let (refused, shown) = run(None, Some(true)).await;
    assert!(refused.is_err() && shown.contains("this is another root key"), "{shown}");
    assert_eq!(fs::read(stick.dir.join(ROOT_PUB_FILE)).unwrap(), stored);
    stick.remove();
}

#[tokio::test]
async fn a_key_copied_too_early_leaves_the_clipboard_with_each_refusal() {
    use super::super::session;
    let stick = Stick::new("copied-early");
    stick.put("request-1.json", &first_stage());
    for (name, text) in [("response-1.json", "an answer"), ("damaged.json", "{"), (ROOT_PUB_FILE, "{")] {
        fs::write(stick.dir.join(name), text).unwrap();
    }
    let board = Board::default();
    let person = Person::new(&board, []);
    let mut out = Vec::new();
    macro_rules! refuses {
        ($command:ident($($given:expr),*), $why:expr) => {
            *lock(&board.held) = sample_key(false);
            let refused = $command($($given,)* &person, &board, &mut out).await;
            assert!(format!("{:#}", refused.unwrap_err()).contains($why), "{}", $why);
            assert_eq!(board.held(), "", "{}", $why);
        };
    }
    let file = |name: &str| stick.dir.join(name);
    refuses!(sign(&file("request-1.json"), &file("response-1.json")), "never replaced");
    refuses!(sign(&file("damaged.json"), &file("response-2.json")), "invalid ceremony request");
    refuses!(session(&stick.out, None), "is the stick in?");
    refuses!(session(&stick.dir, None), "is not a public root file");
    refuses!(session(&stick.dir, Some("lp-1")), "leave out --new");
    refuses!(root_pub(&stick.out, None), "is the stick in?");
    refuses!(root_pub(&stick.dir, Some("lp-1")), "whole party id");
    assert!(out.is_empty(), "refused before the key is asked for: {}", text(&out));
    stick.remove();
}

#[tokio::test]
async fn without_a_terminal_no_session_starts() {
    let stick = Stick::new("session-no-terminal");
    let board = Board::default();
    for new in [Some("lp-1"), None] {
        let refused = super::super::session(&stick.dir, new, &Scripted::none(), &board, &mut Vec::new()).await;
        assert!(refused.unwrap_err().to_string().contains("never read from a file or a pipe"));
    }
    let refused = root_pub(&stick.dir, None, &Scripted::none(), &board, &mut Vec::new()).await;
    assert!(refused.unwrap_err().to_string().contains("never read from a file or a pipe"));
    assert!(board.puts().is_empty() && files_in(&stick.dir).is_empty());
    stick.remove();
}
