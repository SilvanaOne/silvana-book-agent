use signing_gate::local::sample;

use super::*;
use crate::control::prompt::Scripted;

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

fn sheet_of(out: &[u8]) -> Vec<String> {
    text(out)
        .lines()
        .filter(|l| l.len() > 4 && l.as_bytes().get(..2).is_some_and(|n| n.iter().all(u8::is_ascii_digit)))
        .map(str::to_string)
        .collect()
}

/// A seed file holding the sample roots, or the next ones.
fn sample_seed(dir: &Path, next: bool) -> PathBuf {
    let (p384, mldsa65, name) = if next {
        (sample::NEXT_ROOT_P384_SEED, sample::NEXT_ROOT_MLDSA65_SEED, NEXT_ROOT_FILE)
    } else {
        (sample::ROOT_P384_SEED, sample::ROOT_MLDSA65_SEED, ROOT_FILE)
    };
    private_folder(dir).unwrap();
    let record = root_seed::assemble(&[p384; 48], &[mldsa65; 32]).unwrap();
    let path = dir.join(name);
    write_new(&path, root_seed::record_to_hex(&record).as_bytes(), 0o600).unwrap();
    path
}

fn write_request(dir: &Path, request: &CeremonyRequest) -> (PathBuf, Vec<u8>) {
    let json = serde_json::to_vec_pretty(request).unwrap();
    let path = dir.join(format!("request-{}.json", agent_logic::clock::now_micros_i64()));
    fs::write(&path, &json).unwrap();
    (path, json)
}

async fn sign_with(
    dir: &Path,
    request: &CeremonyRequest,
    next_root: bool,
    typed: &str,
) -> (Result<String>, PathBuf, Vec<u8>, String) {
    let root = sample_seed(&dir.join("current"), false);
    let next = next_root.then(|| sample_seed(&dir.join("next"), true));
    let (request_path, json) = write_request(dir, request);
    let response = dir.join(format!("response-{}.json", agent_logic::clock::now_micros_i64()));
    let files = SignFiles {
        request: &request_path,
        root: &root,
        next_root: next.as_deref(),
        response: &response,
    };
    let mut out = Vec::new();
    let result = sign(&files, &Scripted::new([typed]), &mut out).await;
    (result, response, json, text(&out))
}

fn read_response(path: &Path) -> CeremonyResponse {
    CeremonyResponse::from_json(&fs::read(path).unwrap()).unwrap()
}

#[tokio::test]
async fn a_root_folder_is_private_and_never_replaced() {
    let dir = folder("init");
    let mut out = Vec::new();
    let public = init_root(&dir, false, false, &Scripted::none(), &mut out).await.unwrap();
    assert_eq!(fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
    assert_eq!(fs::metadata(dir.join(ROOT_FILE)).unwrap().permissions().mode() & 0o777, 0o600);
    let stored: RootPub = serde_json::from_slice(&fs::read(dir.join(ROOT_PUB_FILE)).unwrap()).unwrap();
    assert_eq!(stored, public);
    assert_eq!(sheet_of(&out).len(), SHEET_LINES);
    assert!(text(&out).contains(&public.namespace));
    let root = read_root(&dir.join(ROOT_FILE)).unwrap();
    assert_eq!(RootPub::of(&root).unwrap(), public);

    let again = init_root(&dir, false, false, &Scripted::none(), &mut Vec::new()).await;
    assert!(again.unwrap_err().to_string().contains("never replaced"));
    let next = init_root(&dir, true, false, &Scripted::none(), &mut Vec::new()).await.unwrap();
    assert_ne!(next.namespace, public.namespace);
    assert!(dir.join(NEXT_ROOT_FILE).is_file());

    fs::set_permissions(dir.join(ROOT_FILE), fs::Permissions::from_mode(0o640)).unwrap();
    assert!(read_root(&dir.join(ROOT_FILE)).unwrap_err().to_string().contains("open to group"));
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o750)).unwrap();
    assert!(init_root(&dir.join("inner"), false, false, &Scripted::none(), &mut Vec::new()).await.is_ok());
    assert!(private_folder(&dir).unwrap_err().to_string().contains("open to group"));
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_new_file_is_linked_in_whole_and_never_over_another() {
    let dir = folder("write");
    private_folder(&dir).unwrap();
    let path = dir.join("file");
    write_new(&path, b"first", 0o600).unwrap();
    assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    let err = write_new(&path, b"second", 0o600).unwrap_err().to_string();
    assert!(err.contains("never replaced"), "{err}");
    assert_eq!(fs::read(&path).unwrap(), b"first");
    let names: Vec<_> = fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(names, vec![std::ffi::OsString::from("file")], "no copy is left beside it");
    fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn a_typed_sheet_restores_its_pair() {
    let dir = folder("sheet");
    let mut out = Vec::new();
    let public = init_root(&dir.join("a"), false, false, &Scripted::none(), &mut out).await.unwrap();
    let lines = sheet_of(&out);
    let mut typed: Vec<String> = lines.clone();
    // One changed digit in 256 keeps the line's one-byte check, so the test takes one that breaks it.
    let third = lines.get(2).unwrap();
    let mistyped = "0123456789abcdef"
        .chars()
        .map(|digit| format!("{}{digit}{}", &third[..4], &third[5..]))
        .find(|line| root_seed::sheet_line(line).is_err())
        .unwrap();
    typed.insert(2, mistyped);
    typed.insert(5, lines.get(6).unwrap().clone());

    let mut out = Vec::new();
    let restored = init_root(&dir.join("b"), false, true, &Scripted::new(typed), &mut out).await.unwrap();
    assert_eq!(restored, public);
    let shown = text(&out);
    assert!(shown.contains("line 3 is mistyped; type it again."), "{shown}");
    assert!(shown.contains("That is line 7; type line 5."), "{shown}");
    assert!(sheet_of(&out).is_empty(), "a restored sheet is not shown again");

    let wrong = lines.get(3).unwrap().clone();
    let typed = [lines.first().unwrap().clone(), wrong.clone(), wrong.clone(), wrong];
    let refused = init_root(&dir.join("c"), false, true, &Scripted::new(typed), &mut Vec::new()).await;
    assert!(refused.unwrap_err().to_string().contains("line 2 was not typed correctly"));
    assert!(!dir.join("c").join(ROOT_FILE).exists());
    fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn a_sheet_is_shown_again_only_once_confirmed() {
    let dir = folder("print");
    let mut out = Vec::new();
    init_root(&dir, false, false, &Scripted::none(), &mut out).await.unwrap();
    let lines = sheet_of(&out);

    let mut out = Vec::new();
    print_sheet(&dir.join(ROOT_FILE), &Scripted::new(["print sheet"]), &mut out).await.unwrap();
    assert_eq!(sheet_of(&out), lines);
    let mut out = Vec::new();
    assert!(print_sheet(&dir.join(ROOT_FILE), &Scripted::new(["yes"]), &mut out).await.is_err());
    assert!(sheet_of(&out).is_empty());
    fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn an_op_rotation_is_signed_once_its_serial_is_typed() {
    let dir = folder("sign-op");
    let (record, request) = sample::verified_op_rotation("lp-1").unwrap();
    let (result, response_path, json, shown) = sign_with(&dir, &request, false, "sign serial 2").await;
    let sha256 = result.unwrap();
    assert!(shown.contains("kind:        op_rotation"), "{shown}");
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
async fn a_recovery_s_first_stage_is_signed_by_the_roots_alone() {
    let dir = folder("sign-recovery");
    let (record, request) = sample::op_recovery("lp-1").unwrap();
    let (result, response_path, json, shown) = sign_with(&dir, &request, false, "sign serial 2").await;
    result.unwrap();
    assert!(
        shown.contains("recovery:    new op keys at hosting serial 2; the current op keys take no part"),
        "{shown}"
    );
    let response = read_response(&response_path);
    assert_eq!(response.signatures.len(), 1);
    ceremony::check_held(&record, &json, &response).unwrap();
    assert!(ceremony::close(&record, &json, &response).is_err(), "the first stage is held");

    let (record, request) = sample::verified_op_recovery_change("lp-1").unwrap();
    let (result, response_path, json, shown) = sign_with(&dir.join("change"), &request, false, "sign serial 2").await;
    result.unwrap();
    assert!(shown.contains("recovery:    the change to the new op keys"), "{shown}");
    let closed = ceremony::close(&record, &json, &read_response(&response_path)).unwrap();
    closed.check_chain().unwrap();
    fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn nothing_is_written_unless_the_request_and_phrase_hold() {
    let dir = folder("sign-refused");
    let (_, request) = sample::verified_op_rotation("lp-1").unwrap();

    let (result, response, _, _) = sign_with(&dir, &request, false, "sign serial 3").await;
    assert!(result.unwrap_err().to_string().contains("not confirmed"));
    assert!(!response.exists());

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

    let (result, _, _, _) = sign_with(&dir.join("n"), &request, true, "sign serial 2").await;
    assert!(result.unwrap_err().to_string().contains("leave out --next-root"));
    fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn a_root_rotation_is_signed_by_both_pairs() {
    let dir = folder("sign-root");
    let (record, request) = sample::verified_root_rotation("lp-1").unwrap();
    let (result, _, _, _) = sign_with(&dir.join("one"), &request, false, "sign serial 2").await;
    assert!(result.unwrap_err().to_string().contains("pass --next-root"));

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
    let next = read_root(&dir.join("both").join("next").join(NEXT_ROOT_FILE)).unwrap();
    fs::write(&next_pub, serde_json::to_vec(&RootPub::of(&next).unwrap()).unwrap()).unwrap();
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
    private_folder(&dir).unwrap();
    let bundle_path = dir.join("op-cert.json");
    fs::write(&bundle_path, serde_json::to_vec(&bundle).unwrap()).unwrap();
    let current = read_root(&sample_seed(&dir.join("current"), false)).unwrap();
    let next = read_root(&sample_seed(&dir.join("next"), true)).unwrap();
    let current_pub = dir.join("root-pub.json");
    let next_pub = dir.join("next-root-pub.json");
    fs::write(&current_pub, serde_json::to_vec(&RootPub::of(&current).unwrap()).unwrap()).unwrap();
    fs::write(&next_pub, serde_json::to_vec(&RootPub::of(&next).unwrap()).unwrap()).unwrap();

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
