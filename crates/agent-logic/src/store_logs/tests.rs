use std::os::unix::ffi::OsStringExt as _;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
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

/// A sink whose first call waits for the test's go, then fails as too large; it keeps every later
/// batch.
fn refused_once_after_go() -> (Deliver, mpsc::Sender<()>, Batches) {
    let (go, wait) = mpsc::channel::<()>();
    let wait = Mutex::new(wait);
    let calls = AtomicUsize::new(0);
    let got: Batches = Arc::default();
    let keep = Arc::clone(&got);
    let send: Deliver = Box::new(move |batch| {
        if calls.fetch_add(1, Ordering::SeqCst) == 0 {
            let _ = wait.lock().unwrap().recv_timeout(Duration::from_secs(10));
            return Err(too_large_error());
        }
        keep.lock().unwrap().push(batch);
        Ok(())
    });
    (send, go, got)
}

/// A sink that fails every call with `error`, counting the calls.
fn always_failing(error: fn() -> anyhow::Error) -> (Deliver, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&calls);
    let send: Deliver = Box::new(move |_| {
        count.fetch_add(1, Ordering::SeqCst);
        Err(error())
    });
    (send, calls)
}

fn too_large_error() -> anyhow::Error {
    anyhow::Error::new(StoreError::new(StoreCode::TooLarge, "the party's log is at its quota for the day"))
}

fn lines(got: &Batches) -> Vec<LogEvent> {
    got.lock().unwrap().iter().flatten().cloned().collect()
}

/// What the drop notes among `events` count, added up.
fn noted(events: &[LogEvent]) -> u64 {
    events
        .iter()
        .filter_map(|e| e.line.split_once(" log lines were dropped")?.0.rsplit('"').next()?.parse::<u64>().ok())
        .sum()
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

/// A log line as the JSON formatter writes one with this message.
fn json_line(message: &str) -> String {
    serde_json::json!({ "fields": { "message": message } }).to_string()
}

/// One test at a time sets the global shipper.
static SHIPPER_TURN: Mutex<()> = Mutex::new(());

/// Holds the turn while the global shipper is set, and clears it when the test ends, also when it fails.
struct ShipperGuard {
    _turn: MutexGuard<'static, ()>,
}

impl ShipperGuard {
    fn install(shipper: &Arc<Shipper>) -> Self {
        let turn = SHIPPER_TURN.lock().unwrap_or_else(PoisonError::into_inner);
        *crate::sync::write(&SHIPPER) = Some(Arc::clone(shipper));
        Self { _turn: turn }
    }
}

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
    let limits = Limits { tick: Duration::from_millis(20), retry: Duration::from_millis(20), ..Limits::default() };
    let shipper = Shipper::start(None, limits, Vec::new(), send).unwrap();
    shipper.push(Level::Warn, "t", b"{}");
    assert!(wait_for(|| !lines(&got).is_empty(), Duration::from_secs(5)));
    assert!(lines(&got)[0].line.contains("log lines were dropped"), "{:?}", lines(&got));
    shipper.stop();
}

#[test]
fn a5_a_refused_batch_with_a_note_adds_the_notes_count_back() {
    let (send, got) = failing(2, || anyhow!("unavailable"));
    let shipper = Shipper::start(None, Limits { queue_events: 2, retry: Duration::from_millis(20), ..slow() }, Vec::new(), send).unwrap();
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
    let shipper = Shipper::start(Some(handle.clone()), slow(), Vec::new(), deliver_to(handle.clone())).unwrap();
    let _guard = ShipperGuard::install(&shipper);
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
    assert_eq!(noted(&all), 2, "the refused line and the one dropped after it: {all:?}");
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
    let party_key = hex::encode(test_keys::dummy::<16>("party_key"));
    let rpc_key = hex::encode(test_keys::fresh::<16>());
    let rpc_url = format!("https://mainnet.example.io/v3/{rpc_key}");
    let vars = [
        ("PARTY_AGENT_PRIVATE_KEY", party_key.as_str()),
        ("ETHEREUM_RPC_URL", rpc_url.as_str()),
        ("API_SECRET", "abc\"defghijklmnopqrs"),
        ("SHORT_TOKEN", "abc"),
        ("AGENT_NAME", "a-long-but-public-agent-name"),
    ];
    let secrets = env(&vars);
    let line = serde_json::json!({ "message": format!("key {} via {} with {} named {} abc", vars[0].1, vars[1].1, vars[2].1, vars[4].1) }).to_string();
    let out = redact(&line, &secrets);
    assert!(out.contains("<redacted PARTY_AGENT_PRIVATE_KEY>") && !out.contains(vars[0].1), "{out}");
    assert!(out.contains("<redacted ETHEREUM_RPC_URL>") && !out.contains(&rpc_key[..8]), "{out}");
    assert!(out.contains("<redacted API_SECRET>") && !out.contains("defghijklmnopqrs"), "the JSON-escaped form too: {out}");
    assert!(out.contains(vars[4].1), "a value no secret name marks stays: {out}");
    assert!(out.contains(" abc"), "a short value is no secret: {out}");

    let jwt = concat!("eyJhbGciOiJNTC1EU0EtNjUifQ", ".eyJzdWIiOiJscC0wMSJ9", ".c2lnbmF0dXJl");
    let line = format!(r#"{{"message":"token {jwt} and Bearer abc.def-123 and https://user:pw@host.example/p?key=v1&x=2#frag"}}"#);
    let out = redact(&line, &[]);
    assert!(!out.contains(jwt) && out.contains("token <redacted jwt>"), "{out}");
    assert!(out.contains("Bearer <redacted>") && !out.contains("abc.def-123"), "{out}");
    assert!(out.contains("https://<redacted>@host.example/p?key=<redacted>&x=<redacted>#frag"), "{out}");
    assert_eq!(redact(r#"{"message":"eyJ alone, and no url://"}"#, &[]), r#"{"message":"eyJ alone, and no url://"}"#);
}

#[test]
fn a2_a_jwt_after_an_escape_a_dash_or_an_underscore_is_masked() {
    let jwt = concat!("eyJhbGciOiJNTC1EU0EtNjUifQ", ".eyJzdWIiOiJscC0wMSJ9", ".c2lnbmF0dXJl");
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
    let _guard = ShipperGuard::install(&shipper);
    let rpc_key = hex::encode(test_keys::fresh::<16>());
    add_secret("ETHEREUM_RPC_URL", &format!("https://node.example/v3/{rpc_key}"));
    let line = shipper.clean(format!(r#"{{"message":"node at node.example/v3/{rpc_key} is slow"}}"#).as_bytes(), false);
    assert!(!line.contains(&rpc_key[..8]) && line.contains("<redacted ETHEREUM_RPC_URL>"), "a key in the path, without the scheme: {line}");
    shipper.stop();
}

#[test]
fn a7_url_parts_short_passwords_trimmed_values_and_api_key_headers_are_masked() {
    let secrets = env(&[
        ("DB_PASSWORD", "hunter22"),
        ("RELAY_URL", concat!("https://relayer:", "p4ssw0rd-relay@relay.example/rpc?apikey=k3y-value-123")),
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

// ---- AR1, AR11, AR16: masking ----

const LONG: usize = 128 * 1024;

/// `piece` repeated to 128 KiB.
fn long(piece: &str) -> String {
    piece.repeat(LONG / piece.len())
}

/// Redacts `text` well within a second: one scan, however its pieces repeat.
fn redacts_at_once(text: &str) {
    let started = Instant::now();
    let _ = redact(text, &[]);
    let took = started.elapsed();
    assert!(took < Duration::from_secs(1), "{took:?} for {:?}…", text.get(..24).unwrap_or(text));
}

#[test]
fn ar1_a_long_run_of_api_key_names_is_scanned_once() {
    let text = long("x-api-key=");
    redacts_at_once(&text);
    assert_eq!(redact(&text, &[]), "x-api-key=<redacted>");
}

#[test]
fn ar1_a_long_line_of_urls_with_queries_is_scanned_once() {
    let text = long("a://b?c=d ");
    redacts_at_once(&text);
    assert!(redact(&text, &[]).starts_with("a://b?c=<redacted> a://b?c=<redacted> "));
}

#[test]
fn ar16_every_masker_scans_a_long_line_once() {
    for piece in [
        "bearer bearer ",
        "Bearer:Bearer:",
        "bearer\\tbearer\\t",
        "Token Token ",
        "authorization:",
        "apikey=",
        "x-auth-token: ",
        "x-api-key:a\\\"",
        "?token=",
        "&key=a",
        "a\\\"a\\\"",
        "\\\\\\\"",
        "://@",
        "eyJ.",
        "://<redacted>",
        "?key=<redacted>",
    ] {
        redacts_at_once(&long(piece));
    }
}

#[test]
fn ar11_a_url_password_is_masked_on_its_own_too() {
    let secrets = env(&[("RELAY_URL", concat!("https://relayer:", "p4ssw0rd-relay@relay.example/rpc"))]);
    let out = redact(&json_line("login refused for p4ssw0rd-relay"), &secrets);
    assert!(!out.contains("p4ssw0rd") && out.contains("<redacted RELAY_URL>"), "{out}");
}

#[test]
fn ar11_auth_words_after_a_tab_or_a_colon_or_in_any_case_are_masked() {
    for message in ["Authorization: Bearer\tc1-tab", "Bearer:c2-colon", "auth bEaReR c3-odd-case", "BASIC\tc4-basic-tab", "x Basic: c5-basic"] {
        let out = redact(&json_line(message), &[]);
        assert!(!out.contains("c1") && !out.contains("c2") && !out.contains("c3") && !out.contains("c4") && !out.contains("c5"), "{out}");
    }
}

#[test]
fn ar11_the_token_scheme_and_authorization_values_are_masked() {
    let out = redact(&json_line("Authorization: Token c1-token-scheme"), &[]);
    assert!(out.contains("Token <redacted>") && !out.contains("c1-token"), "{out}");
    let out = redact(&json_line(r#"headers {"authorization":"c2-no-scheme"}"#), &[]);
    assert!(!out.contains("c2-no-scheme"), "{out}");
    let out = redact(r#"{"fields":{"authorization":"c3-a-field","message":"call"}}"#, &[]);
    assert!(!out.contains("c3-a-field") && out.contains("\"message\":\"call\""), "{out}");
    let out = redact(&json_line("authorization = token c4-lower-scheme"), &[]);
    assert!(out.contains("token <redacted>") && !out.contains("c4-lower"), "{out}");
}

#[test]
fn ar11_api_key_apikey_and_x_auth_token_values_are_masked() {
    for message in ["api-key: c1-dash", "apikey=c2-joined", "X-Auth-Token: c3-auth-token", "API_KEY=c4-underscore", r#"{"Api-Key":"c5-json"}"#] {
        let out = redact(&json_line(message), &[]);
        for gone in ["c1", "c2", "c3", "c4", "c5"] {
            assert!(!out.contains(gone), "{gone}: {out}");
        }
    }
}

#[test]
fn ar11_a_secret_query_value_without_a_scheme_is_masked() {
    let out = redact(&json_line("GET /v1/stream?token=c1-query&market=CC-USDC&access_token=c2-access#top"), &[]);
    assert!(!out.contains("c1-query") && !out.contains("c2-access"), "{out}");
    assert!(out.contains("market=CC-USDC") && out.contains("#top"), "a name with no secret word stays: {out}");
}

#[test]
fn ar11_an_escaped_quote_inside_a_value_does_not_end_it() {
    for message in [r#"x-api-key: ab"cd-rest"#, r#"Bearer ab"cd-rest"#] {
        let out = redact(&json_line(message), &[]);
        assert!(!out.contains("cd-rest") && !out.contains("ab\\\""), "{out}");
    }
    let out = redact(r#"{"fields":{"message":"\"Bearer abc\", next"}}"#, &[]);
    assert!(out.contains("<redacted>\\\", next"), "a closing quote still ends it: {out}");
}

#[test]
fn ar11_double_escaped_text_is_masked() {
    let secrets = env(&[("API_SECRET", "abc\"defghijklmnop")]);
    let body = serde_json::json!({ "secret": "abc\"defghijklmnop" }).to_string();
    let out = redact(&json_line(&format!("body {body}")), &secrets);
    assert!(!out.contains("defghijklmnop") && out.contains("<redacted API_SECRET>"), "{out}");
    let quoted = serde_json::to_string(&serde_json::json!({ "x-api-key": "c1-double" }).to_string()).unwrap();
    let out = redact(&json_line(&format!("body {quoted}")), &[]);
    assert!(!out.contains("c1-double"), "{out}");
}

#[test]
fn ar11_words_that_only_look_like_credentials_stay() {
    for message in ["the token is not a JWT", "authorization failed for lp-01", "basically done", "api-key missing", "a fee token CC"] {
        let line = json_line(message);
        assert_eq!(redact(&line, &[]), line);
    }
}

#[test]
fn ar11_a_url_encoded_key_in_a_query_is_masked_whole() {
    for message in [
        "GET https://api.example.com/v1?apikey=AbC%2Bdef%3D%3D",
        "GET /v1/stream?api_key=AbC%2Bdef",
        "GET /v1/stream?x-auth-token=AbC%2Bdef",
        "GET /v1/stream?authorization=Bearer%20AbCdef",
    ] {
        for text in [message.to_string(), json_line(message)] {
            let out = redact(&text, &[]);
            assert!(!out.contains("def") && out.contains("=<redacted>"), "{out}");
        }
    }
}

#[test]
fn ar11_a_url_value_cut_by_a_key_or_an_auth_word_is_masked_whole() {
    for (message, gone) in [
        ("GET https://api.example.com/v1?apikey=c1:part&x=1", ":part"),
        (concat!("GET https://basic:", "p%40ss@relay.example/rpc"), "%40ss"),
        ("GET /v1/stream?auth=Bearer:c3%2Bpart", "%2Bpart"),
    ] {
        for text in [message.to_string(), json_line(message)] {
            let out = redact(&text, &[]);
            assert!(!out.contains(gone) && out.contains(MASK), "{out}");
        }
    }
}

#[test]
fn ar11_a_credential_after_a_scheme_that_ends_a_url_value_is_masked() {
    for message in [
        "GET https://api.example.com/v1?auth=Bearer c1-spaced",
        "GET /v1/stream?authorization=token c2-scheme",
        "GET /v1/stream?authorization=Basic\tc3-tabbed",
    ] {
        for text in [message.to_string(), json_line(message)] {
            let out = redact(&text, &[]);
            assert!(!out.contains("c1-") && !out.contains("c2-") && !out.contains("c3-"), "{out}");
        }
    }
}

// ---- AR3, AR4, AR5, AR6, AR9: the sender ----

#[test]
fn ar3_a_batch_refused_for_its_info_lines_keeps_its_warnings() {
    let (send, go, got) = refused_once_after_go();
    let shipper = Shipper::start(None, slow(), Vec::new(), send).unwrap();
    shipper.push(Level::Info, "t", br#"{"message":"i1"}"#);
    shipper.push(Level::Error, "t", br#"{"message":"lease lost"}"#);
    shipper.push(Level::Info, "t", br#"{"message":"i2"}"#);
    shipper.push(Level::Warn, "t", br#"{"message":"w"}"#);
    // The refusal comes once all four are queued, whichever of them the refused batch holds.
    go.send(()).unwrap();
    shipper.flush(Duration::from_secs(5));
    let all = lines(&got);
    let texts: Vec<&str> = all.iter().map(|e| e.line.as_str()).collect();
    assert_eq!(texts.len(), 3, "{texts:?}");
    assert!(texts[0].contains("2 log lines were dropped"), "only the INFO lines count: {texts:?}");
    assert!(texts[1].contains("lease lost") && texts[2].contains("\"w\""), "in their order: {texts:?}");
    shipper.stop();
}

#[test]
fn ar3_ar16_a_dir_store_at_its_info_share_still_takes_warnings_and_errors() {
    use agent_store::dir::{DirStore, Quotas, party_folder};
    let root = std::env::temp_dir().join(format!("agent-logs-quota-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let store = DirStore::open_with(root.clone(), Quotas { log_day: 16 * 1024, ..Quotas::default() }).unwrap();
    let handle = StoreHandle::start(scope(), move || Ok(store)).unwrap();
    let shipper = Shipper::start(Some(handle.clone()), slow(), Vec::new(), deliver_to(handle.clone())).unwrap();
    let info = format!(r#"{{"message":"{}"}}"#, "i".repeat(2000));
    for _ in 0..4 {
        shipper.push(Level::Info, "t", info.as_bytes());
    }
    shipper.flush(Duration::from_secs(5));
    // Three more would pass the INFO share, three quarters of the day's quota.
    for _ in 0..3 {
        shipper.push(Level::Info, "t", info.as_bytes());
    }
    shipper.push(Level::Error, "t", br#"{"message":"lease lost"}"#);
    shipper.flush(Duration::from_secs(5));
    shipper.push(Level::Info, "t", br#"{"message":"late info"}"#);
    shipper.push(Level::Warn, "t", br#"{"message":"still here"}"#);
    shipper.flush(Duration::from_secs(5));
    handle.shutdown(Duration::from_secs(5)).unwrap();

    let folder = root.join("logs").join("devnet").join(party_folder(scope().party()).unwrap());
    let mut text = String::new();
    for entry in std::fs::read_dir(&folder).unwrap() {
        text.push_str(&std::fs::read_to_string(entry.unwrap().path()).unwrap());
    }
    let _ = std::fs::remove_dir_all(&root);
    let written: Vec<&str> = text.lines().collect();
    assert_eq!(written.iter().filter(|l| l.contains("iiii")).count(), 4, "the first INFO lines fit");
    assert!(written.iter().any(|l| l.contains("lease lost")), "the error of the refused batch: {written:?}");
    assert!(written.iter().any(|l| l.contains("3 log lines were dropped")), "only its INFO lines count: {written:?}");
    assert!(written.iter().any(|l| l.contains("still here")) && !text.contains("late info"), "only WARN and ERROR after: {written:?}");
    assert!(written.iter().any(|l| l.contains("1 log lines were dropped")), "{written:?}");
}

#[test]
fn ar4_a_failing_store_is_tried_again_after_a_pause_not_at_once() {
    let (send, calls) = always_failing(|| anyhow!("unavailable"));
    let limits = Limits { tick: Duration::from_millis(20), retry: Duration::from_millis(200), ..Limits::default() };
    let shipper = Shipper::start(None, limits, Vec::new(), send).unwrap();
    shipper.push(Level::Warn, "t", b"{}");
    shipper.flush(Duration::from_secs(1));
    std::thread::sleep(Duration::from_millis(500));
    let n = calls.load(Ordering::SeqCst);
    assert!((2..=12).contains(&n), "one try a pause, also after the flush: {n}");
    shipper.stop();
}

#[test]
fn ar4_a_stopped_store_ends_the_sender() {
    let handle = StoreHandle::in_memory(scope(), &MemoryStore::new()).unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let (count, deliver) = (Arc::clone(&calls), deliver_to(handle.clone()));
    let send: Deliver = Box::new(move |batch| {
        count.fetch_add(1, Ordering::SeqCst);
        deliver(batch)
    });
    let limits = Limits { tick: Duration::from_millis(10), retry: Duration::from_millis(10), ..Limits::default() };
    let shipper = Shipper::start(None, limits, Vec::new(), send).unwrap();
    handle.shutdown(Duration::from_secs(5)).unwrap();
    assert!(handle.is_stopped());
    shipper.push(Level::Warn, "t", b"{}");
    assert!(wait_for(|| calls.load(Ordering::SeqCst) == 1, Duration::from_secs(5)));
    shipper.push(Level::Warn, "t", b"{}");
    let started = Instant::now();
    shipper.flush(Duration::from_secs(2));
    assert!(started.elapsed() < Duration::from_millis(500), "{:?}", started.elapsed());
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(calls.load(Ordering::SeqCst), 1, "no call once the store has stopped");
}

#[test]
fn ar5_while_info_lines_are_dropped_their_count_waits_for_a_warning() {
    let (send, got) = failing(1, too_large_error);
    let shipper = Shipper::start(None, Limits { tick: Duration::from_millis(10), ..Limits::default() }, Vec::new(), send).unwrap();
    shipper.push(Level::Info, "t", br#"{"message":"i0"}"#);
    assert!(wait_for(|| got.lock().unwrap().len() == 1, Duration::from_secs(5)), "the refusal's own count goes out alone");
    for _ in 0..50 {
        shipper.push(Level::Info, "t", b"{}");
        std::thread::sleep(Duration::from_millis(2));
    }
    std::thread::sleep(Duration::from_millis(200));
    let batches = got.lock().unwrap().len();
    assert_eq!(batches, 1, "no count on its own every tick: {:?}", lines(&got));
    shipper.push(Level::Warn, "t", br#"{"message":"w"}"#);
    assert!(wait_for(|| got.lock().unwrap().len() == 2, Duration::from_secs(5)));
    let last = got.lock().unwrap()[1].clone();
    assert_eq!(last.len(), 2, "{last:?}");
    assert!(last[0].line.contains("50 log lines were dropped") && last[1].line.contains("\"w\""), "{last:?}");
    shipper.stop();
}

#[test]
fn ar5_while_info_lines_are_dropped_a_lone_count_waits_ten_minutes() {
    let now = Instant::now();
    let mut q = Queue { dropped: 7, quiet_until_ms: i64::MAX, lone_note_at: Some(now), ..Queue::default() };
    assert!(!q.note_due(now, 0));
    let later = now.checked_add(LONE_NOTE_EVERY).unwrap();
    assert!(q.note_due(later, 0));
    q.flushing = 1;
    assert!(q.note_due(now, 0), "a flush takes it at once");
}

#[test]
fn ar6_info_lines_wait_for_the_next_day_of_the_send_or_15_minutes_after_a_midnight() {
    let midnight = 1_766_361_600_000i64;
    assert_eq!(midnight.rem_euclid(DAY_MS), 0);
    assert_eq!(quiet_until(midnight + 12 * 3_600_000), midnight + DAY_MS, "midday: until the next day");
    assert_eq!(quiet_until(midnight - 100), midnight, "sent just before midnight, refused after: until that midnight");
    assert_eq!(quiet_until(midnight + 5 * 60_000), midnight + 20 * 60_000, "sent just after a midnight: 15 minutes");
    assert_eq!(quiet_until(midnight + DAY_SKEW_MS), midnight + DAY_MS);
}

#[test]
fn ar9_a_paused_sender_sleeps_until_the_pause_ends() {
    let limits = Limits::default();
    let now = Instant::now();
    let mut q = Queue::default();
    q.add(LogEvent { unix_ms: 1, level: Level::Warn, target: "t".into(), line: "{}".into() });
    q.urgent = true;
    q.paused_until = now.checked_add(Duration::from_secs(60));
    let mut since = now.checked_sub(Duration::from_secs(5)).unwrap();
    assert_eq!(q.step(&limits, &mut since, now, 0), Step::Wait(Duration::from_secs(60)));
    q.paused_until = None;
    q.retry_at = now.checked_add(Duration::from_millis(300));
    assert_eq!(q.step(&limits, &mut since, now, 0), Step::Wait(Duration::from_millis(300)));
    q.retry_at = None;
    assert_eq!(q.step(&limits, &mut since, now, 0), Step::Send);
}

#[test]
fn ar9_flush_returns_at_once_while_the_sender_is_paused() {
    let (send, _got) = failing(1, too_large_error);
    let shipper = Shipper::start(None, Limits { tick: Duration::from_millis(20), ..Limits::default() }, Vec::new(), send).unwrap();
    shipper.push(Level::Warn, "t", br#"{"message":"w1"}"#);
    assert!(wait_for(|| shipper.dropped() == 1, Duration::from_secs(5)));
    shipper.push(Level::Warn, "t", br#"{"message":"w2"}"#);
    let started = Instant::now();
    shipper.flush(Duration::from_secs(3));
    assert!(started.elapsed() < Duration::from_millis(500), "{:?}", started.elapsed());
    shipper.stop();
}

// ---- AR8, AR12, AR13, AR16, AR18 ----

#[test]
fn ar8_tests_that_set_the_global_shipper_take_turns() {
    let (send, _got) = collecting();
    let first = Shipper::start(None, slow(), Vec::new(), send).unwrap();
    let (send, _got) = collecting();
    let second = Shipper::start(None, slow(), Vec::new(), send).unwrap();
    let (installed, held) = mpsc::channel();
    let one = Arc::clone(&first);
    let holder = std::thread::spawn(move || {
        let _guard = ShipperGuard::install(&one);
        installed.send(()).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        let current = crate::sync::read(&SHIPPER).clone();
        assert!(current.is_some_and(|s| Arc::ptr_eq(&s, &one)), "no other test replaced it meanwhile");
    });
    held.recv().unwrap();
    let started = Instant::now();
    let _guard = ShipperGuard::install(&second);
    assert!(started.elapsed() >= Duration::from_millis(200), "the second waited for its turn");
    holder.join().unwrap();
    first.stop();
    second.stop();
}

#[test]
fn ar12_a_full_queue_drops_its_oldest_info_line_without_a_search() {
    let (send, go, _got) = stalled();
    let limits = Limits { tick: Duration::from_millis(10), ..Limits::default() };
    let shipper = Shipper::start(None, limits, Vec::new(), send).unwrap();
    shipper.push(Level::Warn, "t", b"{}");
    assert!(wait_for(|| shipper.queued() == 0, Duration::from_secs(5)));
    for _ in 1..limits.queue_events {
        shipper.push(Level::Warn, "t", b"{}");
    }
    shipper.push(Level::Info, "t", b"{}");
    let started = Instant::now();
    for _ in 0..20_000 {
        shipper.push(Level::Info, "t", b"{}");
    }
    let took = started.elapsed();
    assert_eq!((shipper.queued(), shipper.dropped()), (limits.queue_events, 20_000));
    assert!(took < Duration::from_secs(2), "{took:?}");
    drop(go);
    shipper.stop();
}

#[test]
fn ar13_limits_past_the_stores_own_are_refused() {
    for limits in [
        Limits { batch_events: MAX_LOG_EVENTS + 1, ..Limits::default() },
        Limits { batch_bytes: MAX_LOG_BYTES + 1, ..Limits::default() },
        Limits { retry: Duration::ZERO, ..Limits::default() },
    ] {
        let (send, _got) = collecting();
        assert!(Shipper::start(None, limits, Vec::new(), send).is_err(), "{limits:?}");
    }
}

#[test]
fn ar16_ar18_a_line_past_the_raw_cap_loses_the_cut_token_and_keeps_its_mark() {
    let secret = "x7".repeat(100);
    let (send, got) = collecting();
    let shipper = Shipper::start(None, slow(), env(&[("API_SECRET", &secret)]), send).unwrap();
    let mut raw = br#"{"message":""#.to_vec();
    while raw.len() + secret.len() + 1 < RAW_MAX - 64 {
        raw.extend_from_slice(secret.as_bytes());
        raw.push(b' ');
    }
    raw.resize(RAW_MAX - 10, b' ');
    raw.extend_from_slice(b"partTOKENpastthecap\"}");
    let writers = Writers { shipper: Arc::clone(&shipper) };
    io::Write::write_all(&mut writers.make_writer(), &raw).unwrap();
    shipper.flush(Duration::from_secs(5));
    let line = lines(&got)[0].line.clone();
    assert!(line.len() < MAX_LOG_LINE, "redaction shrank it: {}", line.len());
    assert!(line.ends_with(CUT_MARK), "{:?}", line.get(line.len() - 40..));
    assert!(!line.contains("partTOKEN") && !line.contains("x7x7"), "{:?}", line.get(line.len() - 40..));
    shipper.stop();
}

#[test]
fn ar16_a8_a_stop_keeps_to_its_limit_while_the_logs_stall() {
    let handle = StoreHandle::in_memory(scope(), &MemoryStore::new()).unwrap();
    let (send, go, _got) = stalled();
    let shipper = Shipper::start(Some(handle.clone()), slow(), Vec::new(), send).unwrap();
    let _guard = ShipperGuard::install(&shipper);
    shipper.push(Level::Warn, "t", b"{}");
    assert!(wait_for(|| shipper.queued() == 0, Duration::from_secs(5)));
    shipper.push(Level::Info, "t", b"{}");
    let limit = Duration::from_secs(2);
    let started = Instant::now();
    handle.shutdown(limit).unwrap();
    let took = started.elapsed();
    assert!(took >= Duration::from_millis(900), "the lines had their share, half the limit: {took:?}");
    assert!(took < limit + Duration::from_millis(300), "{took:?}");
    drop(go);
    shipper.stop();
}

#[test]
fn ar16_every_batch_passes_the_stores_check_under_load() {
    let failures: Arc<Mutex<Vec<String>>> = Arc::default();
    let (delivered, counted) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
    let (fail, lines_in, notes_in) = (Arc::clone(&failures), Arc::clone(&delivered), Arc::clone(&counted));
    let send: Deliver = Box::new(move |batch| {
        if let Err(e) = agent_store::check_batch(&batch) {
            fail.lock().unwrap().push(e.to_string());
        }
        let (notes, rest): (Vec<LogEvent>, Vec<LogEvent>) = batch.into_iter().partition(|e| e.target == OWN_TARGET);
        notes_in.fetch_add(noted(&notes), Ordering::SeqCst);
        lines_in.fetch_add(rest.len() as u64, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(3));
        Ok(())
    });
    let limits = Limits { tick: Duration::from_millis(5), queue_events: 2_000, ..Limits::default() };
    let shipper = Shipper::start(None, limits, Vec::new(), send).unwrap();
    let levels = [Level::Error, Level::Warn, Level::Info, Level::Debug, Level::Trace];
    let pushers: Vec<_> = (0..4)
        .map(|n| {
            let shipper = Arc::clone(&shipper);
            std::thread::spawn(move || {
                for i in 0..2_500usize {
                    let len = if i % 100 == n { MAX_LOG_LINE + 500 } else { 40 + i % 200 };
                    let line = format!(r#"{{"message":"{}"}}"#, "é".repeat(len / 2));
                    shipper.push(levels[(i + n) % 5], "t", line.as_bytes());
                }
            })
        })
        .collect();
    for pusher in pushers {
        pusher.join().unwrap();
    }
    shipper.flush(Duration::from_secs(30));
    assert!(failures.lock().unwrap().is_empty(), "{:?}", failures.lock().unwrap());
    assert_eq!(delivered.load(Ordering::SeqCst) + counted.load(Ordering::SeqCst), 10_000, "every line sent or counted");
    shipper.stop();
}

#[test]
fn ar18_the_drop_note_has_the_timestamp_other_lines_have() {
    let note = drop_note(3, 1_766_361_600_123);
    let json: serde_json::Value = serde_json::from_str(&note.line).unwrap();
    assert_eq!(json["timestamp"], "2025-12-22T00:00:00.123000Z");
    assert_eq!(json["fields"]["message"], "3 log lines were dropped before they reached the store");

    use tracing_subscriber::prelude::*;
    let (send, got) = collecting();
    let shipper = Shipper::start(None, slow(), Vec::new(), send).unwrap();
    let subscriber = tracing_subscriber::registry().with(layer(&shipper));
    tracing::subscriber::with_default(subscriber, || tracing::warn!(target: "agent_logic::settlement", "a line"));
    shipper.flush(Duration::from_secs(5));
    let line: serde_json::Value = serde_json::from_str(&lines(&got)[0].line).unwrap();
    let formatted = line["timestamp"].as_str().unwrap();
    assert_eq!(formatted.len(), "2025-12-22T00:00:00.123000Z".len(), "{formatted}");
    assert!(crate::clock::parse_rfc3339_utc(formatted).is_some(), "{formatted}");
    shipper.stop();
}
