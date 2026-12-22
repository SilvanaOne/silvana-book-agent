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
/// Words after which a credential follows, in any case.
const AUTH_WORDS: [&str; 2] = ["bearer", "basic"];
/// The `Token` scheme, only as written: the word is common in other lines.
const TOKEN_WORD: &str = "Token";
/// What stands between an auth word and its credential.
const AUTH_GAP: &[u8] = b" \t:";
/// Keys whose value is a credential, in any case.
const CREDENTIAL_KEYS: [&str; 6] = ["x-api-key", "api-key", "api_key", "apikey", "x-auth-token", "authorization"];
/// What stands between such a key and its value; a `:` or `=` must be part of it.
const KEY_GAP: &[u8] = b"\"' :=\t";
/// The schemes a key's value may start with, before its credential.
const SCHEMES: [&str; 3] = ["bearer", "basic", "token"];
/// Query names with these words carry credentials, in any case.
const QUERY_SECRET_WORDS: [&str; 9] = ["token", "key", "secret", "pass", "pwd", "auth", "sig", "jwt", "session"];
/// What a credential, a key's value or a URL's part is masked with.
const MASK: &str = "<redacted>";
const DAY_MS: i64 = 86_400_000;
/// A refusal sent this soon after a UTC midnight may still count against the store's day before.
const DAY_SKEW_MS: i64 = 15 * 60 * 1000;
/// How long the sender waits after the store refused a batch of only WARN and ERROR lines as too large.
const LOUD_BACKOFF: Duration = Duration::from_secs(60);
/// While INFO and finer lines are dropped, how often a drop count goes out with no line beside it.
const LONE_NOTE_EVERY: Duration = Duration::from_secs(600);

/// When a batch goes out: at once for WARN and ERROR, otherwise after `tick` or at these sizes.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub tick: Duration,
    pub batch_events: usize,
    pub batch_bytes: usize,
    pub queue_events: usize,
    pub queue_bytes: usize,
    /// How long the sender waits after a batch failed.
    pub retry: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            tick: Duration::from_secs(1),
            batch_events: MAX_LOG_EVENTS,
            batch_bytes: MAX_LOG_BYTES,
            queue_events: MAX_LOG_EVENTS.saturating_mul(4),
            queue_bytes: MAX_LOG_BYTES.saturating_mul(4),
            retry: Duration::from_secs(1),
        }
    }
}

impl Limits {
    /// Limits with room for at least one whole line in a batch and in the queue, and batches the
    /// store takes.
    fn check(&self) -> Result<()> {
        let line = MAX_LOG_LINE.saturating_add(TARGET_MAX).saturating_add(512);
        if self.tick.is_zero()
            || self.retry.is_zero()
            || self.batch_events == 0
            || self.queue_events == 0
            || self.batch_bytes < line
            || self.queue_bytes < line
        {
            bail!("the log limits leave no room for a line");
        }
        if self.batch_events > MAX_LOG_EVENTS || self.batch_bytes > MAX_LOG_BYTES {
            bail!("the log limits pass the store's: at most {MAX_LOG_EVENTS} lines and {MAX_LOG_BYTES} bytes a batch");
        }
        Ok(())
    }
}

/// Delivers one batch to the store.
pub type Deliver = Box<dyn Fn(Vec<LogEvent>) -> Result<()> + Send + Sync>;

/// A batch failed because the store's thread has stopped: nothing can be sent any more.
#[derive(Debug)]
pub struct StoreStopped;

impl std::fmt::Display for StoreStopped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the store has stopped")
    }
}

impl std::error::Error for StoreStopped {}

/// A queued line and its place in the order the lines came in.
#[derive(Clone)]
struct Queued {
    seq: u64,
    event: LogEvent,
}

#[derive(Default)]
struct Queue {
    /// WARN and ERROR lines, oldest first.
    loud: VecDeque<Queued>,
    /// INFO and finer lines, oldest first: a full queue drops these first.
    quiet: VecDeque<Queued>,
    next_seq: u64,
    bytes: usize,
    dropped: u64,
    urgent: bool,
    /// How many flushes wait; meanwhile what is queued goes out at once.
    flushing: usize,
    sending: bool,
    stopped: bool,
    /// The store's thread has stopped.
    closed: bool,
    /// Until then INFO and finer lines are dropped: the store's day is full for them.
    quiet_until_ms: i64,
    /// Until then nothing is sent, after the store refused a batch of only WARN and ERROR.
    paused_until: Option<Instant>,
    /// Until then nothing is sent, after a batch failed.
    retry_at: Option<Instant>,
    /// When a drop count last went out with no line beside it.
    lone_note_at: Option<Instant>,
}

/// What the sending thread does next.
#[derive(Debug, PartialEq, Eq)]
enum Step {
    Send,
    Wait(Duration),
    End,
}

/// A batch taken from the queue: the drop note, the count it carries, then the lines.
struct Batch {
    note: Option<LogEvent>,
    noted: u64,
    lines: Vec<Queued>,
}

impl Queue {
    fn len(&self) -> usize {
        self.loud.len().saturating_add(self.quiet.len())
    }

    fn is_empty(&self) -> bool {
        self.loud.is_empty() && self.quiet.is_empty()
    }

    fn add(&mut self, event: LogEvent) {
        let queued = Queued { seq: self.next_seq, event };
        self.next_seq = self.next_seq.saturating_add(1);
        self.bytes = self.bytes.saturating_add(size(&queued.event));
        if quiet(queued.event.level) {
            self.quiet.push_back(queued);
        } else {
            self.loud.push_back(queued);
        }
    }

    /// Whether the oldest line queued is WARN or ERROR.
    fn loud_first(&self) -> bool {
        match (self.loud.front(), self.quiet.front()) {
            (Some(loud), Some(quiet)) => loud.seq < quiet.seq,
            (loud, _) => loud.is_some(),
        }
    }

    fn oldest(&self) -> Option<&Queued> {
        if self.loud_first() { self.loud.front() } else { self.quiet.front() }
    }

    fn take_oldest(&mut self) -> Option<Queued> {
        let taken = if self.loud_first() { self.loud.pop_front() } else { self.quiet.pop_front() };
        if let Some(q) = &taken {
            self.bytes = self.bytes.saturating_sub(size(&q.event));
        }
        taken
    }

    /// Drops the oldest INFO or finer line, else the oldest line, counting it.
    fn drop_one(&mut self) {
        if let Some(gone) = self.quiet.pop_front().or_else(|| self.loud.pop_front()) {
            self.bytes = self.bytes.saturating_sub(size(&gone.event));
            self.dropped = self.dropped.saturating_add(1);
        }
    }

    /// Drops every queued INFO or finer line, counting them.
    fn drop_quiet(&mut self) {
        let bytes = self.quiet.iter().fold(0usize, |sum, q| sum.saturating_add(size(&q.event)));
        self.dropped = self.dropped.saturating_add(len64(self.quiet.len()));
        self.bytes = self.bytes.saturating_sub(bytes);
        self.quiet.clear();
    }

    /// Puts lines taken before any queued now back in front, in their order.
    fn put_back(&mut self, lines: Vec<Queued>) {
        for q in lines.into_iter().rev() {
            self.bytes = self.bytes.saturating_add(size(&q.event));
            if quiet(q.event.level) {
                self.quiet.push_front(q);
            } else {
                self.loud.push_front(q);
            }
        }
    }

    /// Drops the oldest lines, INFO and finer first, until the queue is within `limits`.
    fn trim(&mut self, limits: &Limits) {
        while !self.is_empty() && (self.len() > limits.queue_events || self.bytes > limits.queue_bytes) {
            self.drop_one();
        }
    }

    /// The end of a pause or a retry wait still running at `now`.
    fn held_until(&self, now: Instant) -> Option<Instant> {
        [self.paused_until, self.retry_at].into_iter().flatten().filter(|until| *until > now).max()
    }

    fn paused(&self, now: Instant) -> bool {
        self.paused_until.is_some_and(|until| until > now)
    }

    /// Whether a drop count goes out even with no line to carry it: while INFO lines are dropped,
    /// at most every [`LONE_NOTE_EVERY`] unless a flush or the stop asks for it.
    fn note_due(&self, now: Instant, now_ms: i64) -> bool {
        self.dropped > 0
            && (now_ms >= self.quiet_until_ms
                || self.flushing > 0
                || self.stopped
                || self.lone_note_at.is_none_or(|at| now.saturating_duration_since(at) >= LONE_NOTE_EVERY))
    }

    /// The next step at `now`; `since` is when the current tick began, moved on when a tick ends
    /// with nothing to send.
    fn step(&self, limits: &Limits, since: &mut Instant, now: Instant, now_ms: i64) -> Step {
        if self.closed {
            return Step::End;
        }
        let waiting = !self.is_empty() || self.note_due(now, now_ms);
        let held = self.held_until(now);
        if self.stopped {
            return if waiting && held.is_none() { Step::Send } else { Step::End };
        }
        if let Some(until) = held {
            return Step::Wait(until.saturating_duration_since(now));
        }
        let mut elapsed = now.saturating_duration_since(*since);
        if elapsed >= limits.tick {
            if waiting {
                return Step::Send;
            }
            *since = now;
            elapsed = Duration::ZERO;
        }
        let full = self.len() >= limits.batch_events || self.bytes >= limits.batch_bytes;
        if waiting && (self.urgent || self.flushing > 0 || full) {
            return Step::Send;
        }
        Step::Wait(limits.tick.saturating_sub(elapsed))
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

/// Until when INFO and finer lines are dropped after the store refused them in a batch sent at
/// `sent_ms`: the next UTC day, but within [`DAY_SKEW_MS`] of a midnight only that long more.
fn quiet_until(sent_ms: i64) -> i64 {
    if sent_ms.rem_euclid(DAY_MS) < DAY_SKEW_MS { sent_ms.saturating_add(DAY_SKEW_MS) } else { next_day_ms(sent_ms) }
}

fn size(e: &LogEvent) -> usize {
    e.line.len().saturating_add(e.target.len())
}

fn len64(n: usize) -> u64 {
    u64::try_from(n).unwrap_or(u64::MAX)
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
    let send = deliver_to(handle.clone());
    let shipper = Shipper::start(Some(handle), Limits::default(), secrets_from_env(std::env::vars_os()), send)?;
    *crate::sync::write(&SHIPPER) = Some(Arc::clone(&shipper));
    Ok(Some(shipper))
}

/// Delivers each batch to `handle`'s store; once its thread has stopped, fails with [`StoreStopped`].
pub fn deliver_to(handle: StoreHandle) -> Deliver {
    Box::new(move |batch| match handle.append_logs_blocking(batch) {
        Ok(()) => Ok(()),
        Err(_) if handle.is_stopped() => Err(anyhow::Error::new(StoreStopped)),
        Err(e) => Err(anyhow::Error::new(e)),
    })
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
        if q.closed {
            return;
        }
        if quiet(level) && now < q.quiet_until_ms {
            q.dropped = q.dropped.saturating_add(1);
            return;
        }
        while !q.is_empty() && (q.len() >= self.limits.queue_events || q.bytes.saturating_add(event_size) > self.limits.queue_bytes) {
            if q.quiet.is_empty() && quiet(level) {
                q.dropped = q.dropped.saturating_add(1);
                return;
            }
            q.drop_one();
        }
        q.add(event);
        q.urgent |= !quiet(level);
        let due = q.urgent || q.len() >= self.limits.batch_events || q.bytes >= self.limits.batch_bytes;
        drop(q);
        if due {
            self.changed.notify_all();
        }
    }

    /// Asks for everything queued, dropped counts included, to go out, and waits for it up to
    /// `limit`; at once while the store refuses even WARN and ERROR lines.
    pub fn flush(&self, limit: Duration) {
        let started = Instant::now();
        let mut q = locked(&self.queue);
        q.flushing = q.flushing.saturating_add(1);
        self.changed.notify_all();
        while (!q.is_empty() || q.sending || q.dropped > 0) && !q.stopped && !q.closed && !q.paused(Instant::now()) {
            let left = limit.saturating_sub(started.elapsed());
            if left.is_zero() {
                break;
            }
            q = self.changed.wait_timeout(q, left).map_or_else(|e| e.into_inner().0, |(g, _)| g);
        }
        q.flushing = q.flushing.saturating_sub(1);
    }

    /// Ends the thread once the queue is empty, or at once while a pause holds it; for tests.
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
        locked(&self.queue).len()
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
        if capped {
            // A token the raw cap cut through is left out: its other part never reached redaction.
            cut_marked(without_partial_token(&redacted), MAX_LOG_LINE)
        } else {
            cut(&redacted, MAX_LOG_LINE)
        }
    }

    fn run(&self, send: &Deliver) {
        SENDING_THREAD.with(|f| f.set(true));
        while let Some(Batch { note, noted, lines }) = self.next_batch() {
            let all = len64(lines.len());
            let quiet_lines = len64(lines.iter().filter(|l| quiet(l.event.level)).count());
            // A mixed batch keeps its WARN and ERROR lines, should the store refuse its INFO lines.
            let loud: Vec<Queued> = if quiet_lines > 0 && quiet_lines < all {
                lines.iter().filter(|l| !quiet(l.event.level)).cloned().collect()
            } else {
                Vec::new()
            };
            let events: Vec<LogEvent> = note.into_iter().chain(lines.into_iter().map(|l| l.event)).collect();
            let sent_ms = now_ms();
            let outcome = if events.is_empty() { Ok(()) } else { send(in_order(events)) };
            let mut q = locked(&self.queue);
            q.sending = false;
            match outcome {
                Ok(()) => {}
                Err(e) if e.downcast_ref::<StoreStopped>().is_some() => q.closed = true,
                Err(e) if too_large(&e) && quiet_lines > 0 => {
                    q.dropped = q.dropped.saturating_add(quiet_lines).saturating_add(noted);
                    q.put_back(loud);
                    q.quiet_until_ms = quiet_until(sent_ms);
                    q.drop_quiet();
                    q.trim(&self.limits);
                    q.urgent = !q.loud.is_empty();
                }
                Err(e) => {
                    q.dropped = q.dropped.saturating_add(all).saturating_add(noted);
                    if too_large(&e) {
                        q.paused_until = Instant::now().checked_add(LOUD_BACKOFF);
                    } else {
                        q.retry_at = Instant::now().checked_add(self.limits.retry);
                    }
                }
            }
            drop(q);
            self.changed.notify_all();
        }
    }

    /// Waits until a batch is due, then takes it, with the dropped count first.
    fn next_batch(&self) -> Option<Batch> {
        let mut q = locked(&self.queue);
        let mut since = Instant::now();
        loop {
            match q.step(&self.limits, &mut since, Instant::now(), now_ms()) {
                Step::End => return None,
                Step::Send => break,
                Step::Wait(wait) => {
                    let wait = wait.max(Duration::from_millis(1));
                    q = self.changed.wait_timeout(q, wait).map_or_else(|e| e.into_inner().0, |(g, _)| g);
                }
            }
        }
        q.paused_until = None;
        q.retry_at = None;
        let noted = q.dropped;
        let note = (noted > 0).then(|| drop_note(noted, q.oldest().map_or_else(now_ms, |o| o.event.unix_ms)));
        q.dropped = 0;
        let mut count = usize::from(note.is_some());
        let mut bytes = note.as_ref().map_or(0, size);
        let mut lines = Vec::new();
        while let Some(next) = q.oldest().map(|o| size(&o.event)) {
            if count >= self.limits.batch_events || bytes.saturating_add(next) > self.limits.batch_bytes {
                break;
            }
            let Some(line) = q.take_oldest() else { break };
            bytes = bytes.saturating_add(next);
            count = count.saturating_add(1);
            lines.push(line);
        }
        if note.is_some() && lines.is_empty() {
            q.lone_note_at = Some(Instant::now());
        }
        q.urgent = !q.loud.is_empty();
        q.sending = true;
        Some(Batch { note, noted, lines })
    }
}

/// The line that says how many lines never reached the store, shaped as the formatter's lines.
fn drop_note(count: u64, unix_ms: i64) -> LogEvent {
    let message = format!("{count} log lines were dropped before they reached the store");
    let line = serde_json::json!({
        "timestamp": timestamp(unix_ms),
        "level": "WARN",
        "fields": { "message": message },
        "target": OWN_TARGET,
    });
    LogEvent { unix_ms, level: Level::Warn, target: OWN_TARGET.to_string(), line: line.to_string() }
}

/// A time as the formatter writes it: RFC 3339 in UTC, to the microsecond.
fn timestamp(unix_ms: i64) -> String {
    i128::from(unix_ms)
        .checked_mul(1_000_000)
        .and_then(|ns| time::OffsetDateTime::from_unix_timestamp_nanos(ns).ok())
        .map(crate::clock::format_rfc3339_micros)
        .unwrap_or_default()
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
        let (whole, trimmed) = (json_inner(&v), json_inner(v.trim()));
        // As written, inside a JSON string, and inside a JSON string that is itself logged as one.
        let all = [json_inner(&whole), json_inner(&trimmed), whole, trimmed, v.trim().to_string(), v];
        for form in all {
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

/// A URL's parts that may hold a key: its user info and the password in it, long path segments
/// and query values.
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
        if let Some((_, password)) = user_info.split_once(':') {
            parts.push(password.to_string());
        }
    }
    parts.extend(path.split('/').skip(1).filter(|s| s.len() >= URL_KEY_MIN).map(str::to_string));
    parts.extend(query.split('&').filter_map(|pair| pair.split_once('=')).map(|(_, v)| v.to_string()));
    parts
}

/// `line` with the secret values, JWTs, credentials after auth words and credential keys, URLs'
/// user info and query values, and query values with secret names masked.
pub fn redact(line: &str, secrets: &[(String, String)]) -> String {
    let mut out = line.to_string();
    for (name, value) in secrets {
        if !value.is_empty() && out.contains(value.as_str()) {
            out = out.replace(value.as_str(), &format!("<redacted {name}>"));
        }
    }
    mask_query_secrets(&mask_urls(&mask_keys(&mask_auth(&mask_jwts(&out)))))
}

fn token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-' || b == b'_'
}

fn credential_char(b: u8) -> bool {
    token_char(b) || b"._~+/=".contains(&b)
}

/// The end of a run of `ok` bytes from `at`, at most `limit`.
fn run_end_within(bytes: &[u8], at: usize, limit: usize, ok: impl Fn(u8) -> bool) -> usize {
    let mut end = at;
    while end < limit && bytes.get(end).is_some_and(|&b| ok(b)) {
        end = end.saturating_add(1);
    }
    end
}

/// The end of a run of `ok` bytes from `at`.
fn run_end(bytes: &[u8], at: usize, ok: impl Fn(u8) -> bool) -> usize {
    run_end_within(bytes, at, bytes.len(), ok)
}

/// The end of a credential from `at`: credential bytes, and escaped quotes (`\"`, also escaped
/// again) with more of it after them.
fn credential_end(bytes: &[u8], at: usize) -> usize {
    let mut end = run_end(bytes, at, credential_char);
    while end > at && bytes.get(end) == Some(&b'\\') {
        let quote = run_end(bytes, end, |b| b == b'\\');
        let next = quote.saturating_add(1);
        if bytes.get(quote) != Some(&b'"') || !bytes.get(next).is_some_and(|&b| credential_char(b)) {
            break;
        }
        end = run_end(bytes, next, credential_char);
    }
    end
}

/// The end of the gap from `at`: bytes of `gap` and escaped tabs (`\t`, also escaped again), and
/// escaped quotes when `quotes`.
fn gap_end(bytes: &[u8], at: usize, gap: &[u8], quotes: bool) -> usize {
    let mut end = at;
    loop {
        end = run_end(bytes, end, |b| gap.contains(&b));
        if bytes.get(end) != Some(&b'\\') {
            return end;
        }
        let escaped = run_end(bytes, end, |b| b == b'\\');
        match bytes.get(escaped) {
            Some(b't') => end = escaped.saturating_add(1),
            Some(b'"') if quotes => end = escaped.saturating_add(1),
            _ => return end,
        }
    }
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

/// Where each of `words` occurs in `haystack`, as (place, length), sorted.
fn occurrences(haystack: &str, words: &[&str]) -> Vec<(usize, usize)> {
    let mut found: Vec<(usize, usize)> = words.iter().flat_map(|w| haystack.match_indices(w).map(|(at, m)| (at, m.len()))).collect();
    found.sort_unstable();
    found
}

/// Cuts for the credential after each of `found`, which `start` finds after a match, if any; a
/// match inside an earlier cut is skipped, so every byte is scanned once.
fn credential_cuts(bytes: &[u8], found: &[(usize, usize)], start: impl Fn(usize) -> Option<usize>) -> Vec<(usize, usize)> {
    let mut cuts = Vec::new();
    let mut covered = 0usize;
    for &(at, len) in found {
        if at < covered {
            continue;
        }
        let Some(from) = start(at.saturating_add(len)) else {
            continue;
        };
        let end = credential_end(bytes, from);
        if end > from {
            cuts.push((from, end));
            covered = end;
        }
    }
    cuts
}

fn mask_auth(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut found = occurrences(&text.to_ascii_lowercase(), &AUTH_WORDS);
    found.extend(occurrences(text, &[TOKEN_WORD]));
    found.sort_unstable();
    let start = |after: usize| Some(gap_end(bytes, after, AUTH_GAP, false)).filter(|start| *start > after);
    splice(text, &credential_cuts(bytes, &found, start), MASK)
}

fn mask_keys(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let bytes = text.as_bytes();
    let found = occurrences(&lower, &CREDENTIAL_KEYS);
    let start = |after: usize| {
        let gap_to = gap_end(bytes, after, KEY_GAP, true);
        // A key named in a sentence has no value: a header, a field or a query gives it one.
        let gap = bytes.get(after..gap_to).unwrap_or_default();
        gap.iter().any(|b| matches!(b, b':' | b'=')).then(|| after_scheme(&lower, bytes, gap_to))
    };
    splice(text, &credential_cuts(bytes, &found, start), MASK)
}

/// Where a value's credential starts: after its scheme word and the spaces after it, if it has one.
fn after_scheme(lower: &str, bytes: &[u8], at: usize) -> usize {
    for scheme in SCHEMES {
        if lower.get(at..).is_some_and(|rest| rest.starts_with(scheme)) {
            let word_end = at.saturating_add(scheme.len());
            let start = run_end(bytes, word_end, |b| b == b' ' || b == b'\t');
            if start > word_end {
                return start;
            }
        }
    }
    at
}

/// The end of a URL's run or value from `at`: a byte `stop` names ends it but an earlier mask does
/// not, so a value a key's or an auth word's mask cut into is still masked whole.
fn url_run_end(text: &str, at: usize, stop: impl Fn(u8) -> bool) -> usize {
    let bytes = text.as_bytes();
    let mut end = run_end(bytes, at, |b| !stop(b));
    while text.get(end..).is_some_and(|rest| rest.starts_with(MASK)) {
        end = run_end(bytes, end.saturating_add(MASK.len()), |b| !stop(b));
    }
    end
}

fn mask_urls(text: &str) -> String {
    let bytes = text.as_bytes();
    let stop = |b: u8| b.is_ascii_whitespace() || b"\"'<>\\".contains(&b);
    let mut cuts = Vec::new();
    let mut i = 0usize;
    while let Some(found) = text.get(i..).and_then(|rest| rest.find("://")) {
        let host_start = i.saturating_add(found).saturating_add(3);
        let end = url_run_end(text, host_start, stop);
        let authority_end = run_end_within(bytes, host_start, end, |b| !b"/?#".contains(&b));
        if let Some(at) = text.get(host_start..authority_end).and_then(|a| a.rfind('@')) {
            cuts.push((host_start, host_start.saturating_add(at)));
        }
        if let Some(q) = text.get(authority_end..end).and_then(|rest| rest.find('?')) {
            let mut j = authority_end.saturating_add(q).saturating_add(1);
            while j < end {
                // Each pair ends within the URL: a search past it would cost the rest of the line.
                let pair_end = run_end_within(bytes, j, end, |b| b != b'&' && b != b'#');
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
    splice(text, &cuts, MASK)
}

/// Query values whose names hold [`QUERY_SECRET_WORDS`], also with no scheme before them
/// (`/stream?token=…`).
fn mask_query_secrets(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let bytes = text.as_bytes();
    let stop = |b: u8| b.is_ascii_whitespace() || b"&#\"'<>\\".contains(&b);
    let mut cuts = Vec::new();
    let mut i = 0usize;
    while let Some(found) = text.get(i..).and_then(|rest| rest.find(['?', '&'])) {
        let name_start = i.saturating_add(found).saturating_add(1);
        let name_end = run_end(bytes, name_start, |b| token_char(b) || b == b'.');
        i = name_end;
        let secret = lower.get(name_start..name_end).is_some_and(|name| QUERY_SECRET_WORDS.iter().any(|w| name.contains(w)));
        if secret && bytes.get(name_end) == Some(&b'=') {
            let value_start = name_end.saturating_add(1);
            let value_end = url_run_end(text, value_start, stop);
            if value_end > value_start {
                cuts.push((value_start, value_end));
            }
            i = value_end;
        }
    }
    splice(text, &cuts, MASK)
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
    cut_marked(text, max)
}

/// At most `max` bytes ending in the mark, cut at a character boundary: the text was cut before.
fn cut_marked(text: &str, max: usize) -> String {
    let keep = max.saturating_sub(CUT_MARK.len());
    let end = if text.len() <= keep {
        text.len()
    } else {
        text.char_indices().map(|(i, _)| i).take_while(|&i| i <= keep).last().unwrap_or(0)
    };
    format!("{}{CUT_MARK}", text.get(..end).unwrap_or_default())
}

#[cfg(test)]
mod tests;
