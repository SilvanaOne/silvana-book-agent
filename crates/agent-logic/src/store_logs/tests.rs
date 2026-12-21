use std::os::unix::ffi::OsStringExt as _;
use std::sync::mpsc;

use agent_store::Scope;
use agent_store::memory::MemoryStore;

use super::*;

type Batches = Arc<Mutex<Vec<Vec<LogEvent>>>>;

fn scope() -> Scope {
    Scope::new("devnet", "lp-01::1220ab").unwrap()
}

fn collecting() -> (Deliver, Batches) {
    let got: Batches = Arc::default();
    let keep = Arc::clone(&got);
    let send: Deliver = Box::new(move |batch| {
        keep.lock().unwrap().push(batch);
        Ok(())
    });
    (send, got)
}

/// A sink the sending thread waits in until the test drops the sender: a stalled store.
fn stalled() -> (Deliver, mpsc::Sender<()>, Batches) {
    let (go, wait) = mpsc::channel::<()>();
    let wait = Mutex::new(wait);
    let got: Batches = Arc::default();
    let keep = Arc::clone(&got);
    let send: Deliver = Box::new(move |batch| {
        let _ = wait.lock().unwrap().recv();
        keep.lock().unwrap().push(batch);
        Ok(())
    });
    (send, go, got)
}

/// A sink that fails its first `failures` calls with `error`, then keeps every batch.
fn failing(failures: u32, error: fn() -> anyhow::Error) -> (Deliver, Batches) {
    let calls = Mutex::new(0u32);
    let got: Batches = Arc::default();
    let keep = Arc::clone(&got);
    let send: Deliver = Box::new(move |batch| {
        let mut n = calls.lock().unwrap();
        *n += 1;
        if *n <= failures {
            return Err(error());
        }
        keep.lock().unwrap().push(batch);
        Ok(())
    });
    (send, got)
}

fn too_large_error() -> anyhow::Error {
    anyhow::Error::new(StoreError::new(StoreCode::TooLarge, "the party's log is at its quota for the day"))
}

fn lines(got: &Batches) -> Vec<LogEvent> {
    got.lock().unwrap().iter().flatten().cloned().collect()
}

fn wait_for(mut done: impl FnMut() -> bool, limit: Duration) -> bool {
    let started = Instant::now();
    while started.elapsed() < limit {
        if done() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    done()
}

fn slow() -> Limits {
    Limits { tick: Duration::from_secs(30), ..Limits::default() }
}

fn env(vars: &[(&str, &str)]) -> Vec<(String, String)> {
    secrets_from_env(vars.iter().map(|(k, v)| (OsString::from(*k), OsString::from(*v))))
}

/// Puts the global shipper back when a test that set it ends, also when it fails.
struct ShipperGuard;

impl Drop for ShipperGuard {
    fn drop(&mut self) {
        *crate::sync::write(&SHIPPER) = None;
    }
}

#[test]
fn a_warning_goes_out_at_once_and_takes_the_waiting_info_lines_along() {
    let (send, got) = collecting();
    let shipper = Shipper::start(None, slow(), Vec::new(), send).unwrap();
    shipper.push(Level::Info, "t", br#"{"message":"first"}"#);
    std::thread::sleep(Duration::from_millis(200));
    assert!(lines(&got).is_empty(), "an info line waits for the tick");
    shipper.push(Level::Warn, "t", br#"{"message":"second"}"#);
    assert!(wait_for(|| lines(&got).len() == 2, Duration::from_secs(5)));
    let all = lines(&got);
    assert_eq!((all[0].level, all[1].level), (Level::Info, Level::Warn));
    shipper.stop();
}

#[test]
fn an_info_line_goes_out_after_the_tick_without_its_newline() {
    let (send, got) = collecting();
    let shipper = Shipper::start(None, Limits { tick: Duration::from_millis(100), ..Limits::default() }, Vec::new(), send).unwrap();
    shipper.push(Level::Info, "t", b"{}\n");
    assert!(wait_for(|| lines(&got).len() == 1, Duration::from_secs(5)));
    assert_eq!(lines(&got)[0].line, "{}");
    shipper.stop();
}

#[test]
fn a_batch_goes_out_once_it_reaches_the_batch_size() {
    let (send, got) = collecting();
    let shipper = Shipper::start(None, Limits { batch_events: 3, ..slow() }, Vec::new(), send).unwrap();
    for _ in 0..3 {
        shipper.push(Level::Info, "t", b"{}");
    }
    assert!(wait_for(|| lines(&got).len() == 3, Duration::from_secs(5)));
    assert!(got.lock().unwrap().iter().all(|batch| batch.len() <= 3));
    shipper.stop();
}

#[test]
fn pushing_never_waits_for_a_stalled_store_and_the_queue_stays_bounded() {
    let (send, go, _got) = stalled();
    let limits = Limits { tick: Duration::from_millis(10), queue_events: 1000, ..Limits::default() };
    let shipper = Shipper::start(None, limits, Vec::new(), send).unwrap();
    shipper.push(Level::Warn, "t", b"{}");
    assert!(wait_for(|| shipper.queued() == 0, Duration::from_secs(5)), "the thread took the first line and waits");
    let started = Instant::now();
    for _ in 0..100_000 {
        shipper.push(Level::Info, "t", br#"{"message":"x"}"#);
    }
    assert!(started.elapsed() < Duration::from_secs(10), "{:?}", started.elapsed());
    assert_eq!(shipper.queued(), 1000);
    assert_eq!(shipper.dropped(), 99_000);
    drop(go);
    shipper.stop();
}

#[test]
fn a_full_queue_drops_the_oldest_quiet_lines_first_and_the_next_batch_counts_them() {
    let (send, go, got) = stalled();
    let limits = Limits { tick: Duration::from_millis(10), queue_events: 3, ..Limits::default() };
    let shipper = Shipper::start(None, limits, Vec::new(), send).unwrap();
    shipper.push(Level::Error, "t", br#"{"message":"held"}"#);
    assert!(wait_for(|| shipper.queued() == 0, Duration::from_secs(5)));
    for (level, text) in [(Level::Warn, "w1"), (Level::Info, "i1"), (Level::Info, "i2"), (Level::Info, "i3"), (Level::Warn, "w2")] {
        shipper.push(level, "t", format!(r#"{{"message":"{text}"}}"#).as_bytes());
    }
    assert_eq!(shipper.dropped(), 2, "i1 and i2 made room");
    drop(go);
    assert!(wait_for(|| lines(&got).len() == 5, Duration::from_secs(5)));
    let all = lines(&got);
    let texts: Vec<&str> = all.iter().map(|e| e.line.as_str()).collect();
    assert!(texts[0].contains("held"), "{texts:?}");
    assert!(texts[1].contains("2 log lines were dropped") && all[1].level == Level::Warn, "{texts:?}");
    assert!(texts[2].contains("w1") && texts[3].contains("i3") && texts[4].contains("w2"), "{texts:?}");
    let note: serde_json::Value = serde_json::from_str(texts[1]).unwrap();
    assert!(note["fields"]["message"].as_str().unwrap().contains("2 log lines"), "the note has the shape of other lines");
    shipper.stop();
}

#[test]
fn a_full_queue_of_warnings_drops_a_new_info_line_rather_than_a_warning() {
    let (send, go, got) = stalled();
    let limits = Limits { tick: Duration::from_millis(10), queue_events: 2, ..Limits::default() };
    let shipper = Shipper::start(None, limits, Vec::new(), send).unwrap();
    shipper.push(Level::Error, "t", b"{}");
    assert!(wait_for(|| shipper.queued() == 0, Duration::from_secs(5)));
    shipper.push(Level::Warn, "t", br#"{"message":"w1"}"#);
    shipper.push(Level::Warn, "t", br#"{"message":"w2"}"#);
    shipper.push(Level::Info, "t", br#"{"message":"i1"}"#);
    assert_eq!((shipper.queued(), shipper.dropped()), (2, 1));
    drop(go);
    assert!(wait_for(|| lines(&got).len() == 4, Duration::from_secs(5)));
    assert!(lines(&got).iter().all(|e| !e.line.contains("i1")));
    shipper.stop();
}

#[test]
fn a_refused_batch_is_dropped_and_the_next_batch_counts_it() {
    let (send, got) = failing(1, || anyhow!("refused"));
    let shipper = Shipper::start(None, Limits { tick: Duration::from_millis(20), ..Limits::default() }, Vec::new(), send).unwrap();
    shipper.push(Level::Warn, "t", b"{}");
    assert!(wait_for(|| !lines(&got).is_empty(), Duration::from_secs(5)));
    assert!(lines(&got)[0].line.contains("log lines were dropped"), "{:?}", lines(&got));
    shipper.stop();
}

#[test]
fn a5_a_refused_batch_with_a_note_adds_the_notes_count_back() {
    let (send, got) = failing(2, || anyhow!("unavailable"));
    let shipper = Shipper::start(None, Limits { queue_events: 2, ..slow() }, Vec::new(), send).unwrap();
    for text in ["i1", "i2", "i3"] {
        shipper.push(Level::Info, "t", format!(r#"{{"message":"{text}"}}"#).as_bytes());
    }
    shipper.push(Level::Warn, "t", br#"{"message":"w"}"#);
    shipper.flush(Duration::from_secs(5));
    let all = lines(&got);
    assert_eq!(all.len(), 1, "{all:?}");
    assert!(all[0].line.contains("4 log lines were dropped"), "two dropped from the queue, then the note and its two lines: {all:?}");
    shipper.stop();
}

#[test]
fn the_final_flush_sends_what_is_queued() {
    let (send, got) = collecting();
    let shipper = Shipper::start(None, slow(), Vec::new(), send).unwrap();
    for _ in 0..5 {
        shipper.push(Level::Info, "t", b"{}");
    }
    shipper.flush(Duration::from_secs(5));
    assert_eq!(lines(&got).len(), 5);
    shipper.stop();
}

#[test]
fn a13_flush_returns_within_its_limit_when_the_store_stalls() {
    let (send, go, _got) = stalled();
    let shipper = Shipper::start(None, slow(), Vec::new(), send).unwrap();
    shipper.push(Level::Warn, "t", b"{}");
    assert!(wait_for(|| shipper.queued() == 0, Duration::from_secs(5)));
    shipper.push(Level::Info, "t", b"{}");
    let started = Instant::now();
    shipper.flush(Duration::from_millis(300));
    assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
    drop(go);
    shipper.stop();
}

#[test]
fn a_handles_shutdown_first_sends_the_queued_lines_to_its_store() {
    let store = MemoryStore::new();
    let handle = StoreHandle::in_memory(scope(), &store).unwrap();
    let sender = handle.clone();
    let send: Deliver = Box::new(move |batch| sender.append_logs_blocking(batch).map_err(anyhow::Error::new));
    let shipper = Shipper::start(Some(handle.clone()), slow(), Vec::new(), send).unwrap();
    let _guard = ShipperGuard;
    *crate::sync::write(&SHIPPER) = Some(Arc::clone(&shipper));
    shipper.push(Level::Info, "t", br#"{"message":"last words"}"#);
    handle.shutdown(Duration::from_secs(4)).unwrap();
    let logs = store.logs(&scope()).unwrap();
    assert_eq!(logs.len(), 1, "{logs:?}");
    assert!(logs[0].line.contains("last words"));
}

#[test]
fn a4_after_the_store_refuses_quiet_lines_as_too_large_only_warnings_go_out() {
    let (send, got) = failing(1, too_large_error);
    let shipper = Shipper::start(None, slow(), Vec::new(), send).unwrap();
    shipper.push(Level::Info, "t", br#"{"message":"i1"}"#);
    shipper.flush(Duration::from_secs(5));
    shipper.push(Level::Info, "t", br#"{"message":"i2"}"#);
    shipper.push(Level::Warn, "t", br#"{"message":"w"}"#);
    assert!(wait_for(|| lines(&got).iter().any(|e| e.line.contains("\"w\"")), Duration::from_secs(5)), "{:?}", lines(&got));
    let all = lines(&got);
    assert!(all.iter().all(|e| !e.line.contains("i1") && !e.line.contains("i2")), "{all:?}");
    let counted: u64 = all.iter().filter_map(|e| e.line.split(" log lines were dropped").next()?.rsplit('"').next()?.parse::<u64>().ok()).sum();
    assert_eq!(counted, 2, "the refused line and the one dropped after it: {all:?}");
    shipper.stop();
}

#[test]
fn a4_a_refused_batch_of_warnings_pauses_the_sender() {
    let (send, got) = failing(1, too_large_error);
    let shipper = Shipper::start(None, Limits { tick: Duration::from_millis(20), ..Limits::default() }, Vec::new(), send).unwrap();
    shipper.push(Level::Warn, "t", br#"{"message":"w1"}"#);
    assert!(wait_for(|| shipper.dropped() == 1, Duration::from_secs(5)));
    shipper.push(Level::Warn, "t", br#"{"message":"w2"}"#);
    std::thread::sleep(Duration::from_millis(400));
    assert!(lines(&got).is_empty(), "nothing goes out while paused");
    shipper.stop();
}

#[test]
fn redaction_masks_secret_env_values_jwts_bearer_values_and_url_secrets() {
    let vars = [
        ("PARTY_AGENT_PRIVATE_KEY", "0123456789abcdef0123456789abcdef"),
        ("ETHEREUM_RPC_URL", "https://mainnet.example.io/v3/9aa3d95b3bc440fa88ea12eaa4456161"),
        ("API_SECRET", "abc\"defghijklmnopqrs"),
        ("SHORT_TOKEN", "abc"),
        ("AGENT_NAME", "a-long-but-public-agent-name"),
    ];
    let secrets = env(&vars);
    let line = serde_json::json!({ "message": format!("key {} via {} with {} named {} abc", vars[0].1, vars[1].1, vars[2].1, vars[4].1) }).to_string();
    let out = redact(&line, &secrets);
    assert!(out.contains("<redacted PARTY_AGENT_PRIVATE_KEY>") && !out.contains(vars[0].1), "{out}");
    assert!(out.contains("<redacted ETHEREUM_RPC_URL>") && !out.contains("9aa3d95b"), "{out}");
    assert!(out.contains("<redacted API_SECRET>") && !out.contains("defghijklmnopqrs"), "the JSON-escaped form too: {out}");
    assert!(out.contains(vars[4].1), "a value no secret name marks stays: {out}");
    assert!(out.contains(" abc"), "a short value is no secret: {out}");

    let jwt = "eyJhbGciOiJNTC1EU0EtNjUifQ.eyJzdWIiOiJscC0wMSJ9.c2lnbmF0dXJl";
    let line = format!(r#"{{"message":"token {jwt} and Bearer abc.def-123 and https://user:pw@host.example/p?key=v1&x=2#frag"}}"#);
    let out = redact(&line, &[]);
    assert!(!out.contains(jwt) && out.contains("token <redacted jwt>"), "{out}");
    assert!(out.contains("Bearer <redacted>") && !out.contains("abc.def-123"), "{out}");
    assert!(out.contains("https://<redacted>@host.example/p?key=<redacted>&x=<redacted>#frag"), "{out}");
    assert_eq!(redact(r#"{"message":"eyJ alone, and no url://"}"#, &[]), r#"{"message":"eyJ alone, and no url://"}"#);
}

#[test]
fn a2_a_jwt_after_an_escape_a_dash_or_an_underscore_is_masked() {
    let jwt = "eyJhbGciOiJNTC1EU0EtNjUifQ.eyJzdWIiOiJscC0wMSJ9.c2lnbmF0dXJl";
    for message in [format!("x:\n{jwt}"), format!("x:\t{jwt}"), format!("id-{jwt}"), format!("id_{jwt}"), format!("\u{1}{jwt}")] {
        let line = serde_json::json!({ "fields": { "message": message } }).to_string();
        let out = redact(&line, &[]);
        assert!(!out.contains("c2lnbmF0dXJl") && out.contains("<redacted jwt>"), "{out}");
    }
}

#[test]
fn a2_a_long_run_of_eyj_is_scanned_once() {
    let text = "eyJ".repeat(MAX_LOG_LINE / 3);
    let started = Instant::now();
    let out = redact(&text, &[]);
    assert_eq!(out, text, "no dots, so nothing to mask");
    assert!(started.elapsed() < Duration::from_secs(1), "{:?}", started.elapsed());
}

#[test]
fn a1_env_names_or_values_that_are_not_utf8_are_skipped() {
    let vars = vec![
        (OsString::from_vec(vec![0xff, 0xfe]), OsString::from("ignored")),
        (OsString::from("API_TOKEN"), OsString::from_vec(vec![0xff; 20])),
        (OsString::from("API_SECRET"), OsString::from("a-secret-value-of-20")),
    ];
    let secrets = secrets_from_env(vars.into_iter());
    assert_eq!(secrets, vec![("API_SECRET".to_string(), "a-secret-value-of-20".to_string())]);
}

#[test]
fn a6_a_secret_across_the_line_cut_is_masked_before_the_cut() {
    let secrets = env(&[("API_SECRET", "s3cr3t-value-0123456789")]);
    let (send, _got) = collecting();
    let shipper = Shipper::start(None, slow(), secrets, send).unwrap();
    let raw = format!("{}s3cr3t-value-0123456789", "a".repeat(MAX_LOG_LINE - 10));
    let line = shipper.clean(raw.as_bytes(), false);
    assert!(line.len() <= MAX_LOG_LINE && !line.contains("s3cr3"), "{}", line.get(line.len() - 40..).unwrap());
    assert_eq!(without_partial_token("keep this TOKENPART"), "keep this ");
    shipper.stop();
}

#[test]
fn a7_a_secret_added_after_the_start_is_masked() {
    let (send, _got) = collecting();
    let shipper = Shipper::start(None, slow(), Vec::new(), send).unwrap();
    let _guard = ShipperGuard;
    *crate::sync::write(&SHIPPER) = Some(Arc::clone(&shipper));
    add_secret("ETHEREUM_RPC_URL", "https://node.example/v3/9aa3d95b3bc440fa88ea12eaa4456161");
    let line = shipper.clean(br#"{"message":"node at node.example/v3/9aa3d95b3bc440fa88ea12eaa4456161 is slow"}"#, false);
    assert!(!line.contains("9aa3d95b") && line.contains("<redacted ETHEREUM_RPC_URL>"), "a key in the path, without the scheme: {line}");
    shipper.stop();
}

#[test]
fn a7_url_parts_short_passwords_trimmed_values_and_api_key_headers_are_masked() {
    let secrets = env(&[
        ("DB_PASSWORD", "hunter22"),
        ("RELAY_URL", "https://relayer:p4ssw0rd-relay@relay.example/rpc?apikey=k3y-value-123"),
        ("PARTY_JWT", "  token-with-spaces-around-it  \r\n"),
    ]);
    let out = redact("pw hunter22, user relayer:p4ssw0rd-relay, key k3y-value-123, jwt token-with-spaces-around-it", &secrets);
    for gone in ["hunter22", "p4ssw0rd", "k3y-value-123", "token-with-spaces"] {
        assert!(!out.contains(gone), "{gone}: {out}");
    }
    let out = redact(r#"{"headers":"Basic dXNlcjpwYXNz, BEARER abcdefgh, x-api-key: k-0123456789, \"X-Api-Key\":\"k-9876543210\""}"#, &[]);
    for gone in ["dXNlcjpwYXNz", "abcdefgh", "k-0123456789", "k-9876543210"] {
        assert!(!out.contains(gone), "{gone}: {out}");
    }
    assert_eq!(redact("x-api-key=x-api-key=v", &[]), "x-api-key=<redacted>", "overlapping runs stay one mask");
}

#[test]
fn a9_transport_lines_below_warn_and_lines_the_filter_refuses_stay_out() {
    use tracing_subscriber::prelude::*;
    let (send, got) = collecting();
    let shipper = Shipper::start(None, slow(), Vec::new(), send).unwrap();
    let subscriber = tracing_subscriber::registry().with(layer(&shipper)).with(tracing_subscriber::EnvFilter::new("agent_logic=info,h2=trace"));
    tracing::subscriber::with_default(subscriber, || {
        tracing::info!(target: "h2::proto", "frame");
        tracing::warn!(target: "h2::proto", "reset");
        tracing::debug!(target: "agent_logic::settlement", "detail");
        tracing::info!(target: "agent_logic::settlement", "step");
    });
    shipper.flush(Duration::from_secs(5));
    let targets: Vec<(Level, String)> = lines(&got).iter().map(|e| (e.level, e.target.clone())).collect();
    assert_eq!(targets, vec![(Level::Warn, "h2::proto".to_string()), (Level::Info, "agent_logic::settlement".to_string())]);
    shipper.stop();
}

#[test]
fn a10_limits_that_leave_no_room_for_a_line_are_refused() {
    for limits in [
        Limits { batch_events: 0, ..Limits::default() },
        Limits { batch_bytes: 1024, ..Limits::default() },
        Limits { queue_events: 0, ..Limits::default() },
        Limits { tick: Duration::ZERO, ..Limits::default() },
    ] {
        let (send, _got) = collecting();
        assert!(Shipper::start(None, limits, Vec::new(), send).is_err(), "{limits:?}");
    }
}

#[test]
fn a13_every_batch_passes_the_stores_check() {
    let failures: Arc<Mutex<Vec<String>>> = Arc::default();
    let seen = Arc::new(Mutex::new(0usize));
    let (fail, count) = (Arc::clone(&failures), Arc::clone(&seen));
    let send: Deliver = Box::new(move |batch| {
        if let Err(e) = agent_store::check_batch(&batch) {
            fail.lock().unwrap().push(e.to_string());
        }
        *count.lock().unwrap() += batch.len();
        Ok(())
    });
    let shipper = Shipper::start(None, Limits { batch_events: 50, tick: Duration::from_millis(5), ..Limits::default() }, Vec::new(), send).unwrap();
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let levels = [Level::Error, Level::Warn, Level::Info, Level::Debug, Level::Trace];
    for _ in 0..600 {
        let len = (next() % (3 * MAX_LOG_LINE as u64)) as usize;
        let mut line: String = std::iter::repeat_n("é", len / 2).collect();
        line.insert_str(0, "\n\r{");
        let target = "t\n".repeat((next() % 300) as usize);
        shipper.push(levels[(next() % 5) as usize], &target, line.as_bytes());
    }
    shipper.flush(Duration::from_secs(20));
    assert!(failures.lock().unwrap().is_empty(), "{:?}", failures.lock().unwrap());
    assert_eq!(*seen.lock().unwrap(), 600);
    shipper.stop();
}

#[test]
fn a13_log_store_off_reads_off_in_any_case() {
    assert!(log_store_off(Some(OsStr::new("off"))) && log_store_off(Some(OsStr::new(" OFF "))));
    assert!(!log_store_off(Some(OsStr::new("on"))) && !log_store_off(None));
    assert!(!log_store_off(Some(OsString::from_vec(vec![0xff]).as_os_str())));
}

#[test]
fn an_event_reaches_the_queue_as_one_json_line_with_its_level_and_target() {
    use tracing_subscriber::prelude::*;
    let (send, got) = collecting();
    let shipper = Shipper::start(None, slow(), Vec::new(), send).unwrap();
    let subscriber = tracing_subscriber::registry().with(layer(&shipper));
    tracing::subscriber::with_default(subscriber, || {
        tracing::warn!(target: "agent_logic::settlement", order = "o-1", "settlement\nwaits");
    });
    assert!(wait_for(|| lines(&got).len() == 1, Duration::from_secs(5)));
    let event = &lines(&got)[0];
    assert_eq!((event.level, event.target.as_str()), (Level::Warn, "agent_logic::settlement"));
    assert!(!event.line.contains('\n'));
    let json: serde_json::Value = serde_json::from_str(&event.line).unwrap();
    assert_eq!(json["fields"]["message"], "settlement\nwaits");
    assert_eq!(json["fields"]["order"], "o-1");
    shipper.stop();
}

#[test]
fn the_sending_threads_own_lines_are_not_queued_again() {
    let (send, _got) = collecting();
    let shipper = Shipper::start(None, slow(), Vec::new(), send).unwrap();
    let writers = Writers { shipper: Arc::clone(&shipper) };
    SENDING_THREAD.with(|f| f.set(true));
    io::Write::write_all(&mut writers.make_writer(), b"{}").unwrap();
    SENDING_THREAD.with(|f| f.set(false));
    assert_eq!(shipper.queued(), 0);
    io::Write::write_all(&mut writers.make_writer(), b"{}").unwrap();
    assert_eq!(shipper.queued(), 1);
    shipper.stop();
}

#[test]
fn a_long_line_is_cut_at_a_character_boundary_within_the_store_limit() {
    let (send, _got) = collecting();
    let shipper = Shipper::start(None, slow(), Vec::new(), send).unwrap();
    let line = shipper.clean("é".repeat(MAX_LOG_LINE).as_bytes(), false);
    assert!(line.len() <= MAX_LOG_LINE && line.ends_with(CUT_MARK), "{}", line.len());
    shipper.stop();
}

#[test]
fn a_batchs_times_never_go_back() {
    let at = |unix_ms| LogEvent { unix_ms, level: Level::Info, target: String::new(), line: String::new() };
    let times: Vec<i64> = in_order(vec![at(5), at(3), at(9)]).iter().map(|e| e.unix_ms).collect();
    assert_eq!(times, vec![5, 5, 9]);
}
