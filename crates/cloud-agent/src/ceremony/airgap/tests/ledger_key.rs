//! The yearly certificate of a ledger service's proof key, with throwaway roots.

use message_signing::PartyPublicKey;
use message_signing::ledger_roots::LedgerRoot;
use message_signing::rpc_proof::{CompositeKeyPair, CompositePublicKey, Expected, LedgerProof};

use super::*;

const PHRASE: &str = "sign ledger key devnet";
const DOMAIN: &str = "rpc.example.com";

pub(super) fn root_of(key: &str, network: &'static str) -> LedgerRoot {
    let root = RootSeed::open(&root_seed::record_from_hex(key).unwrap()).unwrap();
    let [p384, mldsa65] = root.public_keys();
    let sha256 = CompositePublicKey::new(p384, mldsa65).unwrap().root_sha256().unwrap();
    assert_eq!(root.namespace().unwrap(), format!("1220{}", hex::encode(sha256)));
    LedgerRoot { network, sha256 }
}

/// Fails when a part of the line's value is in `text`, its key above all.
pub(super) fn assert_holds_no_proof_of(text: &str, line: &str) {
    assert_holds_none_of(text, line.strip_prefix("LEDGER_PROOF=LP1.").unwrap());
}

/// `ledger_key` for `network` with the root key on the clipboard from the start, as a person may have it.
async fn certify(network: &str, roots: &[LedgerRoot], board: &Board, does: Vec<Does>) -> (Result<()>, String) {
    *lock(&board.held) = sample_key(false);
    let mut out = Vec::new();
    let done = super::super::ledger_key(network, roots, &Person::new(board, does), board, &mut out).await;
    let shown = text(&out);
    for said in [&shown, &format!("{done:?}")] {
        assert_holds_none_of(said, &sample_key(false));
        assert_holds_none_of(said, &sample_key(true));
        board.puts().iter().filter(|put| !put.is_empty()).for_each(|line| assert_holds_no_proof_of(said, line));
    }
    (done, shown)
}

/// The one line that the command gives when all goes well, and what it showed.
async fn line_of(key: &str, roots: &[LedgerRoot]) -> (String, String) {
    let board = Board::default();
    let does = vec![Does::Types(PHRASE), Does::PastesOther(key.to_owned()), Does::Saves];
    let (done, shown) = certify("devnet", roots, &board, does).await;
    done.unwrap();
    assert_eq!(board.held(), "", "the clipboard is empty at the end");
    let line = board.key();
    let puts = board.puts();
    let at = puts.iter().position(|put| !put.is_empty()).unwrap();
    assert!(at > 0 && puts[at + 1..] == [""], "emptied after the key, filled once, emptied at the end");
    (line, shown)
}

fn parsed(line: &str, roots: &[LedgerRoot]) -> LedgerProof {
    LedgerProof::parse(line.strip_prefix("LEDGER_PROOF=").unwrap(), "devnet", roots).unwrap()
}

#[tokio::test]
async fn the_line_on_the_clipboard_lets_the_ledger_service_vouch_for_its_rpc() {
    let roots = [root_of(&sample_key(false), "devnet"), root_of(&sample_key(true), "devnet")];
    let before = agent_logic::clock::now_secs();
    let (line, shown) = line_of(&sample_key(false), &roots).await;
    let after = agent_logic::clock::now_secs();
    assert!(!line.contains(char::is_whitespace) && line.len() < 16_384, "{} characters", line.len());

    let proof = parsed(&line, &roots);
    let certificate = proof.certificate().clone();
    assert!((before..=after).contains(&certificate.not_before));
    assert_eq!(certificate.not_after - certificate.not_before, 365 * 24 * 3600);
    assert_eq!(certificate.root.root_sha256().unwrap(), roots[0].sha256);

    // What an agent checks: the root's signature, and one made with the new key.
    let seconds = certificate.not_before + 60;
    let connection = CompositeKeyPair::from_secrets(
        &test_keys::p384::scalar("cloud_agent.ceremony.ledger_key.connection_p384"),
        &test_keys::mldsa65::seed("cloud_agent.ceremony.ledger_key.connection_mldsa65"),
    )
    .unwrap();
    let answers = test_keys::ed25519::signing_key("cloud_agent.ceremony.ledger_key.answers");
    let answers = PartyPublicKey::from_bytes(answers.verifying_key().as_bytes()).unwrap();
    let signed = proof.statement(DOMAIN, "devnet-1", connection.public().clone(), vec![answers], seconds).unwrap();
    let expected = Expected {
        network: "devnet",
        domain: DOMAIN,
        roots: &roots[..1],
        ledger_public_key: None,
        newest_certificate: 0,
        now: seconds,
    };
    assert_eq!(signed.verify(&expected).unwrap().certificate, certificate);

    let times = [certificate.not_before, certificate.not_after].map(ceremony::utc_text);
    let steps: [&str; 11] = [
        "  network:     devnet\n",
        &format!("from now, {}, for 365 days until {}\n", times[0], times[1]),
        "which agents refuse once they have seen this one",
        &format!("ends in {} or {}\n", &public_of(&sample_key(false)).namespace[..12], &public_of(&sample_key(true)).namespace[..12]),
        "Type 'sign ledger key devnet' to continue: ",
        "Paste a root key of devnet from the password manager (hidden): ",
        &format!("from {} until {}\n", times[0], times[1]),
        &format!("  proof key:   {}\n", hex::encode(&certificate.proof_key.root_sha256().unwrap()[..8])),
        "Press Return here once that is done: ",
        "no longer on the clipboard",
        "Never go back to an older env file",
    ];
    let mut rest = shown.as_str();
    for step in steps {
        rest = rest.split_once(step).unwrap_or_else(|| panic!("no {step:?} in its place: {shown}")).1;
    }
}

#[tokio::test]
async fn every_run_makes_another_proof_key_also_with_the_spare_root() {
    let roots = [root_of(&sample_key(false), "devnet"), root_of(&sample_key(true), "devnet")];
    let mut keys = Vec::new();
    for key in [sample_key(false), sample_key(false), sample_key(true)] {
        let certificate = parsed(&line_of(&key, &roots).await.0, &roots).certificate().clone();
        assert_eq!(certificate.root.root_sha256().unwrap(), root_of(&key, "devnet").sha256);
        assert!(!keys.contains(&certificate.proof_key));
        keys.push(certificate.proof_key);
    }
}

#[tokio::test]
async fn without_a_root_key_of_the_network_or_the_phrase_nothing_is_signed_and_the_clipboard_is_empty() {
    let (key, other) = (sample_key(false), sample_key(true));
    let devnet = || root_of(&key, "devnet");
    let namespace = public_of(&key).namespace;
    let typed = |phrase, pasted: &[&String]| {
        let pastes = pasted.iter().map(|key| Does::PastesOther((*key).clone()));
        std::iter::once(Does::Types(phrase)).chain(pastes).collect::<Vec<_>>()
    };
    let short = key[1..].to_string();
    let cases = [
        // This release knows no root key at all, or none for this network
        ("devnet", vec![], vec![], "this release knows no root key for the network devnet".to_owned()),
        ("mainnet", vec![devnet()], vec![], "this release knows no root key for the network mainnet".to_owned()),
        // The phrase
        ("devnet", vec![devnet()], typed("sign ledger key mainnet", &[&key]), "not confirmed".to_owned()),
        ("devnet", vec![devnet()], vec![], "not confirmed within".to_owned()),
        // The key
        ("devnet", vec![devnet()], typed(PHRASE, &[]), "nothing was entered within".to_owned()),
        ("devnet", vec![devnet()], typed(PHRASE, &[&short, &short, &short, &key]), "not pasted in 3 tries".to_owned()),
        (
            "devnet",
            vec![root_of(&other, "devnet")],
            typed(PHRASE, &[&key]),
            format!("this is not a root key of devnet. Namespace: {namespace}, which this release knows for no network"),
        ),
        (
            "mainnet",
            vec![root_of(&other, "mainnet"), devnet()],
            typed("sign ledger key mainnet", &[&key]),
            format!("this is not a root key of mainnet. Namespace: {namespace}, which this release knows for devnet"),
        ),
    ];
    for (network, roots, does, why) in cases {
        let board = Board::default();
        let (done, shown) = certify(network, &roots, &board, does).await;
        let err = format!("{:#}", done.unwrap_err());
        assert!(err.contains(&why), "{err}");
        assert!(board.puts().iter().all(String::is_empty) && !shown.contains("Signed"), "{shown}");
        assert_eq!(board.held(), "", "{err}");
        assert!(!err.contains("void"), "{err}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_line_that_was_not_put_into_the_file_is_void_and_gone() {
    let roots = [root_of(&sample_key(false), "devnet")];
    let to_the_end = || vec![Does::Types(PHRASE), Does::PastesOther(sample_key(false))];
    // Nobody presses Return, or the third put, which is the line, fails.
    for fails in [None, Some(2)] {
        let board = Board { fails, ..Board::default() };
        let (done, shown) = certify("devnet", &roots, &board, to_the_end()).await;
        let err = format!("{:#}", done.unwrap_err());
        assert!(err.contains("is void: run the command again"), "{err}");
        assert!(!shown.contains("no longer on the clipboard"), "{shown}");
        assert_eq!(board.held(), "");
    }

    let (board, mut out) = (Board::default(), Vec::new());
    let person = Person::new(&board, [to_the_end(), vec![Does::NeverAnswers]].concat());
    let mut work = Box::pin(super::super::ledger_key("devnet", &roots, &person, &board, &mut out));
    assert!(tokio::time::timeout(Duration::from_secs(60), &mut work).await.is_err(), "it waits for Return");
    assert!(board.held().starts_with("LEDGER_PROOF="));
    drop(work);
    assert_eq!(board.held(), "", "a stop takes the line back");
}

#[tokio::test]
async fn what_was_copied_since_stays_and_a_paste_into_the_terminal_does_not_count() {
    let roots = [root_of(&sample_key(false), "devnet")];
    let board = Board::default();
    let does = vec![
        Does::Types(PHRASE),
        Does::PastesOther(sample_key(false)),
        Does::PastesOther("other words".to_owned()),
        Does::Types(""),
    ];
    let (done, shown) = certify("devnet", &roots, &board, does).await;
    done.unwrap();
    assert!(shown.contains("That came to this terminal. The line belongs in the env file."), "{shown}");
    assert_eq!(shown.matches("Press Return here").count(), 2, "{shown}");
    assert_eq!(board.held(), "other words");
}

#[tokio::test]
async fn without_a_terminal_nothing_is_certified() {
    let roots = [root_of(&sample_key(false), "devnet")];
    let (board, mut out) = (Board::default(), Vec::new());
    let refused = super::super::ledger_key("devnet", &roots, &Scripted::none(), &board, &mut out).await;
    assert!(refused.unwrap_err().to_string().contains("never read from a file or a pipe"));
    assert!(out.is_empty() && board.puts().is_empty());
}
