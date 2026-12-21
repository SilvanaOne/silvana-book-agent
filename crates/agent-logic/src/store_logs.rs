//! In signer mode the agent's log lines also go to the store: redacted, queued without waiting,
//! and sent in batches by a thread of their own.

use std::cell::Cell;
use std::collections::VecDeque;
use std::ffi::{OsStr, OsString};
use std::io;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use agent_store::{Level, LogEvent, MAX_LOG_BYTES, MAX_LOG_EVENTS, MAX_LOG_LINE, MAX_LOG_TIME_MS, StoreCode, StoreError};
use anyhow::{Result, anyhow, bail};
use tracing_subscriber::Layer as _;
use tracing_subscriber::filter::filter_fn;
use tracing_subscriber::fmt::MakeWriter;

use crate::store::StoreHandle;

/// `LOG_STORE=off` keeps the logs out of the store.
pub const LOG_STORE_ENV: &str = "LOG_STORE";
/// The longest a stop waits for the queued lines.
pub const FLUSH_LIMIT: Duration = Duration::from_secs(3);
const TARGET_MAX: usize = 256;
const CUT_MARK: &str = " [cut]";
const OWN_TARGET: &str = "agent_logic::store_logs";
/// The raw text one event may carry into redaction: twice a store line, so a cut never splits a secret.
const RAW_MAX: usize = MAX_LOG_LINE.saturating_mul(2);
/// Env names whose values never leave the process.
const SECRET_NAMES: [&str; 7] = ["JWT", "TOKEN", "SECRET", "PASSWORD", "PRIVATE_KEY", "MNEMONIC", "SEED"];
const SECRET_MIN: usize = 16;
/// Names with these words mark shorter values too.
const SHORT_SECRET_NAMES: [&str; 2] = ["PASSWORD", "SECRET"];
const SHORT_SECRET_MIN: usize = 8;
/// A URL path segment this long is taken for a key.
const URL_KEY_MIN: usize = 20;
/// The store's own transport: its lines below WARN stay out of the store.
const TRANSPORT_TARGETS: [&str; 4] = ["h2", "hyper", "tower", "tonic"];
/// Words after which a credential follows in a header or a log line.
const AUTH_WORDS: [&str; 6] = ["Bearer ", "bearer ", "BEARER ", "Basic ", "basic ", "BASIC "];
const DAY_MS: i64 = 86_400_000;
/// How long the sender waits after the store refused a batch of only WARN and ERROR lines as too large.
const LOUD_BACKOFF: Duration = Duration::from_secs(60);

/// When a batch goes out: at once for WARN and ERROR, otherwise after `tick` or at these sizes.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub tick: Duration,
    pub batch_events: usize,
    pub batch_bytes: usize,
    pub queue_events: usize,
    pub queue_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            tick: Duration::from_secs(1),
            batch_events: MAX_LOG_EVENTS,
            batch_bytes: MAX_LOG_BYTES,
            queue_events: MAX_LOG_EVENTS.saturating_mul(4),
            queue_bytes: MAX_LOG_BYTES.saturating_mul(4),
        }
    }
}

impl Limits {
    /// Limits with room for at least one whole line in a batch and in the queue.
    fn check(&self) -> Result<()> {
        let line = MAX_LOG_LINE.saturating_add(TARGET_MAX).saturating_add(512);
        if self.tick.is_zero() || self.batch_events == 0 || self.queue_events == 0 || self.batch_bytes < line || self.queue_bytes < line {
            bail!("the log limits leave no room for a line");
        }
        Ok(())
    }
}

/// Delivers one batch to the store.
pub type Deliver = Box<dyn Fn(Vec<LogEvent>) -> Result<()> + Send + Sync>;

#[derive(Default)]
struct Queue {
    events: VecDeque<LogEvent>,
    bytes: usize,
    /// How many queued lines are INFO or finer.
    quiet: usize,
    dropped: u64,
    urgent: bool,
    flushing: bool,
    sending: bool,
    stopped: bool,
    /// Until then INFO and finer lines are dropped: the store's day is full for them.
    quiet_until_ms: i64,
    /// Until then nothing is sent, after the store refused a batch of only WARN and ERROR.
    paused_until: Option<Instant>,
}

impl Queue {
    fn add(&mut self, event: LogEvent) {
        self.bytes = self.bytes.saturating_add(size(&event));
        if quiet(event.level) {
            self.quiet = self.quiet.saturating_add(1);
        }
        self.events.push_back(event);
    }

    fn forget(&mut self, event: &LogEvent) {
        self.bytes = self.bytes.saturating_sub(size(event));
        if quiet(event.level) {
            self.quiet = self.quiet.saturating_sub(1);
        }
    }

    /// Drops every queued INFO or finer line, counting them.
    fn drop_quiet(&mut self) {
        let before = self.events.len();
        self.events.retain(|e| !quiet(e.level));
        let gone = before.saturating_sub(self.events.len());
        self.dropped = self.dropped.saturating_add(u64::try_from(gone).unwrap_or(u64::MAX));
        self.bytes = self.events.iter().fold(0usize, |sum, e| sum.saturating_add(size(e)));
        self.quiet = 0;
    }
}

/// The queue of one process's log lines and the thread that sends them.
pub struct Shipper {
    queue: Mutex<Queue>,
    changed: Condvar,
    limits: Limits,
    secrets: RwLock<Vec<(String, String)>>,
    handle: Option<StoreHandle>,
}

thread_local! {
    static SENDING_THREAD: Cell<bool> = const { Cell::new(false) };
}

static SHIPPER: RwLock<Option<Arc<Shipper>>> = RwLock::new(None);

fn locked(queue: &Mutex<Queue>) -> MutexGuard<'_, Queue> {
    queue.lock().unwrap_or_else(PoisonError::into_inner)
}

fn now_ms() -> i64 {
    let ms = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    i64::try_from(ms).unwrap_or(MAX_LOG_TIME_MS).clamp(0, MAX_LOG_TIME_MS)
}

/// The first millisecond of the UTC day after `ms`'s.
fn next_day_ms(ms: i64) -> i64 {
    ms.div_euclid(DAY_MS).saturating_add(1).saturating_mul(DAY_MS)
}

fn size(e: &LogEvent) -> usize {
    e.line.len().saturating_add(e.target.len())
}

fn quiet(level: Level) -> bool {
    matches!(level, Level::Info | Level::Debug | Level::Trace)
}

fn too_large(e: &anyhow::Error) -> bool {
    e.downcast_ref::<StoreError>().is_some_and(|s| s.code() == StoreCode::TooLarge)
}

/// The process's store and its logs: started once, when the store is installed and logs may go there.
pub fn start_for_installed() -> Result<Option<Arc<Shipper>>> {
    let Some(handle) = crate::store::installed() else {
        return Ok(None);
    };
    if log_store_off(std::env::var_os(LOG_STORE_ENV).as_deref()) {
        return Ok(None);
    }
    let sender = handle.clone();
    let send: Deliver = Box::new(move |batch| sender.append_logs_blocking(batch).map_err(anyhow::Error::new));
    let shipper = Shipper::start(Some(handle), Limits::default(), secrets_from_env(std::env::vars_os()), send)?;
    *crate::sync::write(&SHIPPER) = Some(Arc::clone(&shipper));
    Ok(Some(shipper))
}

/// Whether a `LOG_STORE` value keeps the logs out of the store.
pub fn log_store_off(value: Option<&OsStr>) -> bool {
    value.and_then(OsStr::to_str).is_some_and(|v| v.trim().eq_ignore_ascii_case("off"))
}

/// A value that entered the env after the start, masked from now on as those found then are.
pub fn add_secret(name: &str, value: &str) {
    let shipper = crate::sync::read(&SHIPPER).clone();
    if let Some(shipper) = shipper {
        shipper.add_secrets(secret_forms(name, value));
    }
}

/// Before `handle` stops: what is queued is sent, within `limit`.
pub fn flush_before_stop(handle: &StoreHandle, limit: Duration) {
    let shipper = crate::sync::read(&SHIPPER).clone();
    if let Some(shipper) = shipper
        && shipper.handle.as_ref() == Some(handle)
    {
        shipper.flush(limit);
    }
}

fn transport(target: &str) -> bool {
    TRANSPORT_TARGETS.iter().any(|t| target.starts_with(t))
}

/// A JSON formatting layer whose lines go to `shipper`; the store's transport only from WARN up.
pub fn layer<S>(shipper: &Arc<Shipper>) -> impl tracing_subscriber::Layer<S>
where
    S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
{
    tracing_subscriber::fmt::layer()
        .json()
        .with_ansi(false)
        .with_current_span(true)
        .with_span_list(false)
        .with_writer(Writers { shipper: Arc::clone(shipper) })
        .with_filter(filter_fn(|meta| matches!(*meta.level(), tracing::Level::ERROR | tracing::Level::WARN) || !transport(meta.target())))
}

impl Shipper {
    /// Starts the sending thread; `send` delivers one batch.
    pub fn start(handle: Option<StoreHandle>, limits: Limits, secrets: Vec<(String, String)>, send: Deliver) -> Result<Arc<Self>> {
        limits.check()?;
        let shipper = Arc::new(Self { queue: Mutex::new(Queue::default()), changed: Condvar::new(), limits, secrets: RwLock::new(secrets), handle });
        let running = Arc::clone(&shipper);
        std::thread::Builder::new()
            .name("agent-logs".to_string())
            .spawn(move || running.run(&send))
            .map_err(|e| anyhow!("the log thread did not start: {e}"))?;
        Ok(shipper)
    }

    /// Queues one formatted line; never waits for the store.
    pub fn push(&self, level: Level, target: &str, raw: &[u8]) {
        self.push_line(level, target, raw, false);
    }

    /// As `push`; `capped` says the raw text was cut before it reached here.
    fn push_line(&self, level: Level, target: &str, raw: &[u8], capped: bool) {
        let now = now_ms();
        let event = LogEvent { unix_ms: now, level, target: cut(&single_line(target), TARGET_MAX), line: self.clean(raw, capped) };
        let event_size = size(&event);
        let mut q = locked(&self.queue);
        if quiet(level) && now < q.quiet_until_ms {
            q.dropped = q.dropped.saturating_add(1);
            return;
        }
        while !q.events.is_empty()
            && (q.events.len() >= self.limits.queue_events || q.bytes.saturating_add(event_size) > self.limits.queue_bytes)
        {
            let first_quiet = if q.quiet > 0 { q.events.iter().position(|e| quiet(e.level)) } else { None };
            let at = match first_quiet {
                Some(at) => at,
                None if quiet(level) => {
                    q.dropped = q.dropped.saturating_add(1);
                    return;
                }
                None => 0,
            };
            if let Some(gone) = q.events.remove(at) {
                q.forget(&gone);
                q.dropped = q.dropped.saturating_add(1);
            }
        }
        q.add(event);
        q.urgent |= !quiet(level);
        let due = q.urgent || q.events.len() >= self.limits.batch_events || q.bytes >= self.limits.batch_bytes;
        drop(q);
        if due {
            self.changed.notify_all();
        }
    }

    /// Asks for everything queued, dropped counts included, to go out, and waits for it up to `limit`.
    pub fn flush(&self, limit: Duration) {
        let started = Instant::now();
        let mut q = locked(&self.queue);
        q.flushing = true;
        self.changed.notify_all();
        while (!q.events.is_empty() || q.sending || q.dropped > 0) && !q.stopped {
            let left = limit.saturating_sub(started.elapsed());
            if left.is_zero() {
                break;
            }
            q = self.changed.wait_timeout(q, left).map_or_else(|e| e.into_inner().0, |(g, _)| g);
        }
    }

    /// Ends the thread once the queue is empty; for tests.
    pub fn stop(&self) {
        locked(&self.queue).stopped = true;
        self.changed.notify_all();
    }

    /// How many lines were dropped and not yet reported.
    pub fn dropped(&self) -> u64 {
        locked(&self.queue).dropped
    }

    /// How many lines wait in the queue.
    pub fn queued(&self) -> usize {
        locked(&self.queue).events.len()
    }

    fn add_secrets(&self, more: Vec<(String, String)>) {
        let mut secrets = crate::sync::write(&self.secrets);
        secrets.extend(more);
        sort_secrets(&mut secrets);
    }

    fn clean(&self, raw: &[u8], capped: bool) -> String {
        let text = String::from_utf8_lossy(raw);
        let line = single_line(text.trim_end_matches(['\n', '\r']));
        let redacted = redact(&line, &crate::sync::read(&self.secrets));
        // A token the raw cap cut through is left out: its other part never reached redaction.
        let kept = if capped { without_partial_token(&redacted) } else { redacted.as_str() };
        cut(kept, MAX_LOG_LINE)
    }

    fn run(&self, send: &Deliver) {
        SENDING_THREAD.with(|f| f.set(true));
        while let Some((batch, note)) = self.next_batch() {
            let lines = u64::try_from(batch.len()).unwrap_or(u64::MAX).saturating_sub(u64::from(note > 0));
            let had_quiet = batch.iter().any(|e| quiet(e.level));
            let outcome = if batch.is_empty() { Ok(()) } else { send(in_order(batch)) };
            let mut q = locked(&self.queue);
            q.sending = false;
            if let Err(e) = outcome {
                q.dropped = q.dropped.saturating_add(lines).saturating_add(note);
                if too_large(&e) && had_quiet {
                    q.quiet_until_ms = next_day_ms(now_ms());
                    q.drop_quiet();
                } else if too_large(&e) {
                    q.paused_until = Instant::now().checked_add(LOUD_BACKOFF);
                }
            }
            if q.flushing && q.events.is_empty() && q.dropped == 0 {
                q.flushing = false;
            }
            drop(q);
            self.changed.notify_all();
        }
    }

    /// Waits until a batch is due, then takes it, with the dropped count first; also returns that count.
    fn next_batch(&self) -> Option<(Vec<LogEvent>, u64)> {
        let mut q = locked(&self.queue);
        let mut since = Instant::now();
        loop {
            let waiting = !q.events.is_empty() || q.dropped > 0;
            if q.stopped && !waiting {
                return None;
            }
            let paused = !q.stopped && q.paused_until.is_some_and(|until| Instant::now() < until);
            let full = q.events.len() >= self.limits.batch_events || q.bytes >= self.limits.batch_bytes;
            let due = !paused && (q.urgent || q.flushing || q.stopped || full || since.elapsed() >= self.limits.tick);
            if due && waiting {
                break;
            }
            if due {
                q.flushing = false;
                since = Instant::now();
                self.changed.notify_all();
            }
            let wait = self.limits.tick.saturating_sub(since.elapsed()).max(Duration::from_millis(5));
            q = self.changed.wait_timeout(q, wait).map_or_else(|e| e.into_inner().0, |(g, _)| g);
        }
        q.paused_until = None;
        let note = q.dropped;
        let mut batch = Vec::new();
        let mut bytes = 0usize;
        if note > 0 {
            let first = q.events.front().map_or_else(now_ms, |e| e.unix_ms);
            let message = format!("{note} log lines were dropped before they reached the store");
            let line = serde_json::json!({ "level": "WARN", "fields": { "message": message }, "target": OWN_TARGET });
            let event = LogEvent { unix_ms: first, level: Level::Warn, target: OWN_TARGET.to_string(), line: line.to_string() };
            bytes = size(&event);
            batch.push(event);
            q.dropped = 0;
        }
        while let Some(front) = q.events.front() {
            let next = size(front);
            if batch.len() >= self.limits.batch_events || bytes.saturating_add(next) > self.limits.batch_bytes {
                break;
            }
            if let Some(e) = q.events.pop_front() {
                bytes = bytes.saturating_add(next);
                q.forget(&e);
                batch.push(e);
            }
        }
        q.urgent = q.events.len() > q.quiet;
        q.sending = true;
        Some((batch, note))
    }
}

/// A batch's times never go back, as the store requires, even when the clock does.
fn in_order(mut batch: Vec<LogEvent>) -> Vec<LogEvent> {
    let mut last = 0i64;
    for e in &mut batch {
        e.unix_ms = e.unix_ms.max(last);
        last = e.unix_ms;
    }
    batch
}

struct Writers {
    shipper: Arc<Shipper>,
}

/// One event's text, queued when the formatter drops it; nothing from the sending thread itself.
struct EventWriter {
    shipper: Option<Arc<Shipper>>,
    level: Level,
    target: String,
    buf: Vec<u8>,
    capped: bool,
}

impl io::Write for EventWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let room = RAW_MAX.saturating_sub(self.buf.len());
        self.capped |= bytes.len() > room;
        self.buf.extend_from_slice(bytes.get(..bytes.len().min(room)).unwrap_or_default());
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for EventWriter {
    fn drop(&mut self) {
        if let Some(shipper) = self.shipper.take()
            && !self.buf.is_empty()
        {
            shipper.push_line(self.level, &self.target, &self.buf, self.capped);
        }
    }
}

impl<'a> MakeWriter<'a> for Writers {
    type Writer = EventWriter;

    fn make_writer(&'a self) -> EventWriter {
        self.writer(Level::Info, "")
    }

    fn make_writer_for(&'a self, meta: &tracing::Metadata<'_>) -> EventWriter {
        let level = match *meta.level() {
            tracing::Level::ERROR => Level::Error,
            tracing::Level::WARN => Level::Warn,
            tracing::Level::INFO => Level::Info,
            tracing::Level::DEBUG => Level::Debug,
            tracing::Level::TRACE => Level::Trace,
        };
        self.writer(level, meta.target())
    }
}

impl Writers {
    fn writer(&self, level: Level, target: &str) -> EventWriter {
        let own = SENDING_THREAD.with(Cell::get) || target.starts_with(OWN_TARGET);
        let shipper = (!own).then(|| Arc::clone(&self.shipper));
        EventWriter { shipper, level, target: target.to_string(), buf: Vec::new(), capped: false }
    }
}

/// The secret values among `vars`, longest first; names and values that are not UTF-8 are skipped.
pub fn secrets_from_env(vars: impl Iterator<Item = (OsString, OsString)>) -> Vec<(String, String)> {
    let mut found: Vec<(String, String)> = vars
        .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
        .flat_map(|(name, value)| secret_forms(&name, &value))
        .collect();
    sort_secrets(&mut found);
    found
}

fn sort_secrets(secrets: &mut Vec<(String, String)>) {
    secrets.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then_with(|| a.1.cmp(&b.1)));
    secrets.dedup_by(|a, b| a.1 == b.1);
}

/// Each form of one env value to mask, if its name or its shape marks it as a secret.
fn secret_forms(name: &str, value: &str) -> Vec<(String, String)> {
    let upper = name.to_ascii_uppercase();
    let min = if SHORT_SECRET_NAMES.iter().any(|s| upper.contains(s)) { SHORT_SECRET_MIN } else { SECRET_MIN };
    let mut values = Vec::new();
    if SECRET_NAMES.iter().any(|s| upper.contains(s)) && value.trim().len() >= min {
        values.push(value.to_string());
    }
    if upper.ends_with("_URL") && url_holds_a_secret(value) {
        values.push(value.to_string());
        values.extend(url_secret_parts(value));
    }
    let mut forms = Vec::new();
    for v in values {
        for form in [v.clone(), v.trim().to_string(), json_inner(&v), json_inner(v.trim())] {
            if form.len() >= SHORT_SECRET_MIN && !forms.iter().any(|(_, f): &(String, String)| *f == form) {
                forms.push((name.to_string(), form));
            }
        }
    }
    forms
}

/// `value` as it reads inside a JSON string.
fn json_inner(value: &str) -> String {
    let escaped = serde_json::to_string(value).unwrap_or_default();
    escaped.strip_prefix('"').and_then(|s| s.strip_suffix('"')).unwrap_or_default().to_string()
}

fn url_holds_a_secret(value: &str) -> bool {
    let Some((_, rest)) = value.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    authority.contains('@') || rest.contains('?') || rest.split(['/', '?', '#']).skip(1).any(|segment| segment.len() >= URL_KEY_MIN)
}

/// A URL's parts that may hold a key: its user info, long path segments and query values.
fn url_secret_parts(value: &str) -> Vec<String> {
    let Some((_, rest)) = value.split_once("://") else {
        return Vec::new();
    };
    let rest = rest.split('#').next().unwrap_or_default();
    let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
    let mut parts = Vec::new();
    let authority = path.split('/').next().unwrap_or_default();
    if let Some((user_info, _)) = authority.rsplit_once('@') {
        parts.push(user_info.to_string());
    }
    parts.extend(path.split('/').skip(1).filter(|s| s.len() >= URL_KEY_MIN).map(str::to_string));
    parts.extend(query.split('&').filter_map(|pair| pair.split_once('=')).map(|(_, v)| v.to_string()));
    parts
}

/// `line` with the secret values, JWTs, credentials after auth words and API-key headers, and URLs'
/// user info and query values masked.
pub fn redact(line: &str, secrets: &[(String, String)]) -> String {
    let mut out = line.to_string();
    for (name, value) in secrets {
        if !value.is_empty() && out.contains(value.as_str()) {
            out = out.replace(value.as_str(), &format!("<redacted {name}>"));
        }
    }
    mask_urls(&mask_api_keys(&mask_auth(&mask_jwts(&out))))
}

fn token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-' || b == b'_'
}

fn credential_char(b: u8) -> bool {
    token_char(b) || b"._~+/=".contains(&b)
}

/// The end of a run of `ok` bytes from `at`.
fn run_end(bytes: &[u8], at: usize, ok: impl Fn(u8) -> bool) -> usize {
    let mut end = at;
    while bytes.get(end).is_some_and(|&b| ok(b)) {
        end = end.saturating_add(1);
    }
    end
}

/// Joins `text`'s pieces, putting `mask` over each byte range `cuts` names (sorted, ASCII bounds);
/// a range that starts inside an earlier one is already covered.
fn splice(text: &str, cuts: &[(usize, usize)], mask: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut at = 0usize;
    for &(from, to) in cuts {
        if from < at {
            continue;
        }
        out.push_str(text.get(at..from).unwrap_or_default());
        out.push_str(mask);
        at = to;
    }
    out.push_str(text.get(at..).unwrap_or_default());
    out
}

fn mask_jwts(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut cuts = Vec::new();
    let mut i = 0usize;
    while let Some(found) = text.get(i..).and_then(|rest| rest.find("eyJ")) {
        let start = i.saturating_add(found);
        let mut end = run_end(bytes, start, token_char);
        let mut dots = 0u8;
        while dots < 2 && bytes.get(end) == Some(&b'.') {
            end = run_end(bytes, end.saturating_add(1), token_char);
            dots = dots.saturating_add(1);
        }
        if dots == 2 && end.saturating_sub(start) >= 20 {
            cuts.push((start, end));
        }
        // A later `eyJ` in the same run sees the same dots and a shorter span, so it cannot match.
        i = end.max(start.saturating_add(3));
    }
    splice(text, &cuts, "<redacted jwt>")
}

/// Cuts for the credential runs that follow each place `found` gives.
fn credential_runs(bytes: &[u8], starts: impl Iterator<Item = usize>) -> Vec<(usize, usize)> {
    let mut cuts: Vec<(usize, usize)> =
        starts.filter_map(|start| Some((start, run_end(bytes, start, credential_char))).filter(|(s, e)| e > s)).collect();
    cuts.sort_unstable();
    cuts.dedup();
    cuts
}

fn mask_auth(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut starts = Vec::new();
    for word in AUTH_WORDS {
        let mut i = 0usize;
        while let Some(found) = text.get(i..).and_then(|rest| rest.find(word)) {
            let start = i.saturating_add(found).saturating_add(word.len());
            starts.push(start);
            i = start;
        }
    }
    splice(text, &credential_runs(bytes, starts.into_iter()), "<redacted>")
}

fn mask_api_keys(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let bytes = text.as_bytes();
    let mut starts = Vec::new();
    let mut i = 0usize;
    while let Some(found) = lower.get(i..).and_then(|rest| rest.find("x-api-key")) {
        let after = i.saturating_add(found).saturating_add("x-api-key".len());
        starts.push(run_end(bytes, after, |b| b"\"': =\\".contains(&b)));
        i = after;
    }
    splice(text, &credential_runs(bytes, starts.into_iter()), "<redacted>")
}

fn mask_urls(text: &str) -> String {
    let bytes = text.as_bytes();
    let stop = |b: u8| b.is_ascii_whitespace() || b"\"'<>\\".contains(&b);
    let mut cuts = Vec::new();
    let mut i = 0usize;
    while let Some(found) = text.get(i..).and_then(|rest| rest.find("://")) {
        let host_start = i.saturating_add(found).saturating_add(3);
        let end = run_end(bytes, host_start, |b| !stop(b));
        let authority_end = run_end(bytes, host_start, |b| !stop(b) && !b"/?#".contains(&b));
        if let Some(at) = text.get(host_start..authority_end).and_then(|a| a.rfind('@')) {
            cuts.push((host_start, host_start.saturating_add(at)));
        }
        if let Some(q) = text.get(authority_end..end).and_then(|rest| rest.find('?')) {
            let mut j = authority_end.saturating_add(q).saturating_add(1);
            while j < end {
                let pair_end = run_end(bytes, j, |b| b != b'&' && b != b'#').min(end);
                if let Some(eq) = text.get(j..pair_end).and_then(|pair| pair.find('=')) {
                    let value_start = j.saturating_add(eq).saturating_add(1);
                    if pair_end > value_start {
                        cuts.push((value_start, pair_end));
                    }
                }
                if bytes.get(pair_end) == Some(&b'#') {
                    break;
                }
                j = pair_end.saturating_add(1);
            }
        }
        i = end.max(host_start);
    }
    splice(text, &cuts, "<redacted>")
}

/// `text` without the credential-like run it ends in.
fn without_partial_token(text: &str) -> &str {
    text.trim_end_matches(|c: char| u8::try_from(c).is_ok_and(|b| credential_char(b) || b == b'%'))
}

fn single_line(text: &str) -> String {
    text.replace(['\n', '\r'], " ")
}

/// At most `max` bytes, cut at a character boundary with a mark.
fn cut(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let keep = max.saturating_sub(CUT_MARK.len());
    let end = text.char_indices().map(|(i, _)| i).take_while(|&i| i <= keep).last().unwrap_or(0);
    format!("{}{CUT_MARK}", text.get(..end).unwrap_or_default())
}

#[cfg(test)]
mod tests;
