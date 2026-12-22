//! One thread per process holds the store's client and leases; async and blocking callers reach
//! it alike, and its runtime outlives the agent's own.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use agent_store::client::{CALL_TIMEOUT, SignerStore};
use agent_store::{
    Expect, Item, Lease, LeaseStore, LogEvent, LogSink, Scope, StateKey, StateStore, StoreCode, StoreError, Version,
};
use anyhow::{Result, anyhow, bail};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tracing::warn;

use super::{HeldLease, RELEASE_LIMIT, RENEW_EVERY, code, holder, lease, timed_out};
use crate::signer::{SIGNER_JWT_ENV, SignerLink, Wire};

/// How long the thread may take to start and build its client.
const START_LIMIT: Duration = Duration::from_secs(10);
/// Added to a call's own limit while its caller waits for the answer.
const MARGIN: Duration = Duration::from_secs(1);

/// Present while a `store import` has not finished; nothing starts on such a store.
pub const IMPORT_INCOMPLETE: &str = "import-incomplete";
/// Set by `cloud-agent store export`: the agent runs from the folder it went to, not the store.
pub const EXPORTED: &str = "exported";

/// The lease that guards a key: a write is sent only while this process holds it.
pub fn lease_for(key: &str) -> Option<&'static str> {
    match key {
        "net-positions.json" | "traffic-topup-payment.json" | IMPORT_INCOMPLETE | EXPORTED => Some(lease::AGENT),
        "fill-state.json" => Some(lease::FILL),
        "control/counters.json" => Some(lease::COUNTERS),
        "usdcx/burns.json" => Some(lease::USDCX_BURNS),
        "usdcx/deposits.json" => Some(lease::USDCX_DEPOSITS),
        "usdcx/onboard.json" => Some(lease::USDCX_ONBOARD),
        "env/agent-control-head" => Some(lease::CONTROL),
        k if k.starts_with("agent-state/") => Some(lease::AGENT),
        k if k.starts_with("sessions/") => Some(lease::SESSIONS),
        k if k.starts_with("control/") => Some(lease::CONTROL),
        k if k.starts_with("ceremonies/") => Some(lease::CEREMONIES),
        _ => None,
    }
}

enum Op {
    Get(StateKey),
    Put { key: StateKey, value: Vec<u8>, expect: Expect },
    Delete { key: StateKey, expect: Expect },
    List(String),
    Take { name: &'static str, wait: Duration },
    Release { id: u64 },
    AppendLogs(Vec<LogEvent>),
    /// Stop by `by`, the caller's deadline: the leases first, then the log appends in flight.
    Shutdown { by: Option<Instant> },
}

enum Answer {
    Item(Option<Item>),
    Version(Version),
    Done,
    Keys(Vec<StateKey>),
    Lease { taken: Taken, lost: watch::Receiver<bool> },
}

/// A lease taken for a caller, released when dropped unless it becomes the caller's guard: a
/// caller that stopped waiting leaves no lease behind.
struct Taken {
    id: u64,
    tx: mpsc::UnboundedSender<Request>,
    kept: bool,
}

impl Taken {
    fn keep(mut self) -> u64 {
        self.kept = true;
        self.id
    }
}

impl Drop for Taken {
    fn drop(&mut self) {
        if !self.kept {
            let _ = self.tx.send((Op::Release { id: self.id }, Responder::Nobody));
        }
    }
}

type Reply = std::result::Result<Answer, anyhow::Error>;

enum Responder {
    Async(oneshot::Sender<Reply>),
    Blocking(SyncSender<Reply>),
    Nobody,
}

impl Responder {
    /// Whether a caller was still waiting for the answer.
    fn send(self, reply: Reply) -> bool {
        match self {
            Self::Async(tx) => tx.send(reply).is_ok(),
            Self::Blocking(tx) => tx.try_send(reply).is_ok(),
            Self::Nobody => false,
        }
    }
}

type Request = (Op, Responder);

fn failed(code: StoreCode, reason: &str) -> anyhow::Error {
    anyhow::Error::new(StoreError::new(code, reason.to_string()))
}

fn gone() -> anyhow::Error {
    failed(StoreCode::Unavailable, "the store's thread has stopped")
}

fn store_error(e: anyhow::Error) -> StoreError {
    match e.downcast::<StoreError>() {
        Ok(e) => e,
        Err(other) => StoreError::new(StoreCode::Internal, format!("{other:#}")),
    }
}

fn mixed() -> StoreError {
    StoreError::new(StoreCode::Internal, "the store's thread gave another answer")
}

/// The store of one scope, reached through its thread; clones share it.
#[derive(Clone)]
pub struct StoreHandle {
    scope: Scope,
    tx: mpsc::UnboundedSender<Request>,
    done: Arc<Mutex<Option<Receiver<()>>>>,
    /// The version each key this process writes alone was last written or read at.
    own: Arc<Mutex<HashMap<String, Expect>>>,
}

/// Handles are the same store when they share one thread, as clones do.
impl PartialEq for StoreHandle {
    fn eq(&self, other: &Self) -> bool {
        self.scope == other.scope && Arc::ptr_eq(&self.done, &other.done)
    }
}

impl Eq for StoreHandle {}

impl std::fmt::Debug for StoreHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoreHandle").field("scope", &self.scope).finish_non_exhaustive()
    }
}

impl StoreHandle {
    /// The signer's store for `scope`, its client built on the handle's own thread.
    pub fn connect(link: &SignerLink, scope: Scope) -> Result<Self> {
        let link = link.clone();
        Self::start(scope, move || {
            let token = link.token.as_ref().ok_or_else(|| anyhow!("{SIGNER_JWT_ENV} is needed to reach the store"))?;
            let wire = Wire::open(&link)?;
            SignerStore::new(wire.channel().clone()).with_bearer(token.as_str()).map_err(|e| code(&e))
        })
    }

    /// A store in memory for `scope`, for tests; clones of `store` share its contents.
    #[cfg(any(test, feature = "testkit"))]
    pub fn in_memory(scope: Scope, store: &agent_store::memory::MemoryStore) -> Result<Self> {
        let store = store.clone();
        Self::start(scope, move || Ok(store))
    }

    /// Starts the thread; `connect` builds the client inside its runtime.
    pub fn start<S, F>(scope: Scope, connect: F) -> Result<Self>
    where
        S: StateStore + LeaseStore + LogSink + Clone + 'static,
        F: FnOnce() -> Result<S> + Send + 'static,
    {
        let (tx, rx) = mpsc::unbounded_channel::<Request>();
        let (ready_tx, ready_rx) = sync_channel::<std::result::Result<(), String>>(1);
        let (done_tx, done_rx) = sync_channel::<()>(1);
        let served = scope.clone();
        let own = tx.downgrade();
        std::thread::Builder::new()
            .name("agent-store".to_string())
            .spawn(move || run(served, connect, (rx, own), &ready_tx, &done_tx))
            .map_err(|e| anyhow!("the store's thread did not start: {e}"))?;
        match ready_rx.recv_timeout(START_LIMIT) {
            Ok(Ok(())) => Ok(Self { scope, tx, done: Arc::new(Mutex::new(Some(done_rx))), own: Arc::default() }),
            Ok(Err(reason)) => bail!("the store did not start: {reason}"),
            Err(_) => bail!("the store did not start in time"),
        }
    }

    pub fn scope(&self) -> &Scope {
        &self.scope
    }

    pub async fn get(&self, key: &StateKey) -> agent_store::Result<Option<Item>> {
        match self.ask(Op::Get(key.clone()), CALL_TIMEOUT).await? {
            Answer::Item(item) => Ok(item),
            _ => Err(mixed()),
        }
    }

    /// Fenced by the key's lease ([`lease_for`]), which this process must hold.
    pub async fn put(&self, key: &StateKey, value: &[u8], expect: &Expect) -> agent_store::Result<Version> {
        let op = Op::Put { key: key.clone(), value: value.to_vec(), expect: expect.clone() };
        match self.ask(op, CALL_TIMEOUT).await? {
            Answer::Version(version) => Ok(version),
            _ => Err(mixed()),
        }
    }

    pub async fn delete(&self, key: &StateKey, expect: &Expect) -> agent_store::Result<()> {
        match self.ask(Op::Delete { key: key.clone(), expect: expect.clone() }, CALL_TIMEOUT).await? {
            Answer::Done => Ok(()),
            _ => Err(mixed()),
        }
    }

    pub async fn list(&self, prefix: &str) -> agent_store::Result<Vec<StateKey>> {
        match self.ask(Op::List(prefix.to_string()), CALL_TIMEOUT).await? {
            Answer::Keys(keys) => Ok(keys),
            _ => Err(mixed()),
        }
    }

    pub fn get_blocking(&self, key: &StateKey) -> agent_store::Result<Option<Item>> {
        match self.ask_blocking(Op::Get(key.clone()), CALL_TIMEOUT).map_err(store_error)? {
            Answer::Item(item) => Ok(item),
            _ => Err(mixed()),
        }
    }

    pub fn put_blocking(&self, key: &StateKey, value: &[u8], expect: &Expect) -> agent_store::Result<Version> {
        let op = Op::Put { key: key.clone(), value: value.to_vec(), expect: expect.clone() };
        match self.ask_blocking(op, CALL_TIMEOUT).map_err(store_error)? {
            Answer::Version(version) => Ok(version),
            _ => Err(mixed()),
        }
    }

    pub fn delete_blocking(&self, key: &StateKey, expect: &Expect) -> agent_store::Result<()> {
        let op = Op::Delete { key: key.clone(), expect: expect.clone() };
        match self.ask_blocking(op, CALL_TIMEOUT).map_err(store_error)? {
            Answer::Done => Ok(()),
            _ => Err(mixed()),
        }
    }

    /// Writes a key this process alone writes, expecting the version it last wrote or read, so a
    /// write that lands late cannot replace a newer one; a conflict reads the version again once.
    pub fn put_own_blocking(&self, key: &StateKey, value: &[u8]) -> agent_store::Result<Version> {
        let written = self.own_change(key, |expect| self.put_blocking(key, value, expect))?;
        self.remember(key, Expect::Version(written.clone()));
        Ok(written)
    }

    /// [`StoreHandle::put_own_blocking`] for a removal.
    pub fn delete_own_blocking(&self, key: &StateKey) -> agent_store::Result<()> {
        self.own_change(key, |expect| self.delete_blocking(key, expect))?;
        self.remember(key, Expect::Absent);
        Ok(())
    }

    fn own_change<T>(&self, key: &StateKey, change: impl Fn(&Expect) -> agent_store::Result<T>) -> agent_store::Result<T> {
        let known = self.own.lock().unwrap_or_else(PoisonError::into_inner).get(key.as_str()).cloned();
        let expect = match known {
            Some(expect) => expect,
            None => self.read_own(key)?,
        };
        match change(&expect) {
            Err(e) if e.code() == StoreCode::Conflict => change(&self.read_own(key)?),
            other => other,
        }
    }

    fn read_own(&self, key: &StateKey) -> agent_store::Result<Expect> {
        let expect = self.get_blocking(key)?.map_or(Expect::Absent, |item| Expect::Version(item.version));
        self.remember(key, expect.clone());
        Ok(expect)
    }

    fn remember(&self, key: &StateKey, expect: Expect) {
        self.own.lock().unwrap_or_else(PoisonError::into_inner).insert(key.as_str().to_string(), expect);
    }

    pub fn list_blocking(&self, prefix: &str) -> agent_store::Result<Vec<StateKey>> {
        match self.ask_blocking(Op::List(prefix.to_string()), CALL_TIMEOUT).map_err(store_error)? {
            Answer::Keys(keys) => Ok(keys),
            _ => Err(mixed()),
        }
    }

    /// Takes a lease, waiting up to `wait` while another holder has it ([`super::LeaseBusy`]);
    /// the thread renews it until the guard goes.
    pub async fn lease(&self, name: &'static str, wait: Duration) -> Result<LeaseGuard> {
        let answer = self.ask_raw(Op::Take { name, wait }, wait.saturating_add(CALL_TIMEOUT)).await?;
        self.guard(name, answer)
    }

    pub fn lease_blocking(&self, name: &'static str, wait: Duration) -> Result<LeaseGuard> {
        let answer = self.ask_blocking(Op::Take { name, wait }, wait.saturating_add(CALL_TIMEOUT))?;
        self.guard(name, answer)
    }

    /// One batch of log lines, as the store's `AppendLogs` takes it.
    pub fn append_logs_blocking(&self, events: Vec<LogEvent>) -> agent_store::Result<()> {
        match self.ask_blocking(Op::AppendLogs(events), CALL_TIMEOUT).map_err(store_error)? {
            Answer::Done => Ok(()),
            _ => Err(mixed()),
        }
    }

    /// Sends the queued log lines (half of `limit`, at most 3 s), releases every lease it holds
    /// and stops the thread, all within `limit`; needs no runtime.
    pub fn shutdown(&self, limit: Duration) -> Result<()> {
        let logs = limit.checked_div(2).unwrap_or_default().min(crate::store_logs::FLUSH_LIMIT);
        self.shutdown_with_logs(limit, logs)
    }

    /// As [`Self::shutdown`], giving the queued log lines `logs` of the `limit`.
    pub fn shutdown_with_logs(&self, limit: Duration, logs: Duration) -> Result<()> {
        let started = Instant::now();
        crate::store_logs::flush_before_stop(self, logs.min(limit));
        let (tx, rx) = sync_channel(1);
        if self.tx.send((Op::Shutdown { by: started.checked_add(limit) }, Responder::Blocking(tx))).is_ok() {
            let _ = rx.recv_timeout(limit.saturating_sub(started.elapsed()));
        }
        let done = self.done.lock().unwrap_or_else(PoisonError::into_inner).take();
        match done {
            Some(done) => done
                .recv_timeout(limit.saturating_sub(started.elapsed()))
                .map_err(|_| anyhow!("the store's thread did not stop in time")),
            None => Ok(()),
        }
    }

    /// Whether the store's thread has stopped, so no call reaches the store any more.
    pub fn is_stopped(&self) -> bool {
        self.tx.is_closed()
    }

    fn guard(&self, name: &'static str, answer: Answer) -> Result<LeaseGuard> {
        match answer {
            Answer::Lease { taken, lost } => Ok(LeaseGuard { name, id: taken.keep(), lost, tx: self.tx.clone(), released: false }),
            _ => Err(anyhow::Error::new(mixed())),
        }
    }

    async fn ask(&self, op: Op, limit: Duration) -> agent_store::Result<Answer> {
        self.ask_raw(op, limit).await.map_err(store_error)
    }

    async fn ask_raw(&self, op: Op, limit: Duration) -> Reply {
        let (tx, rx) = oneshot::channel();
        self.tx.send((op, Responder::Async(tx))).map_err(|_| gone())?;
        match tokio::time::timeout(limit.saturating_add(MARGIN), rx).await {
            Ok(Ok(reply)) => reply,
            Ok(Err(_)) => Err(gone()),
            Err(_) => Err(anyhow::Error::new(timed_out())),
        }
    }

    fn ask_blocking(&self, op: Op, limit: Duration) -> Reply {
        let (tx, rx) = sync_channel(1);
        self.tx.send((op, Responder::Blocking(tx))).map_err(|_| gone())?;
        match rx.recv_timeout(limit.saturating_add(MARGIN)) {
            Ok(reply) => reply,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Err(anyhow::Error::new(timed_out())),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Err(gone()),
        }
    }
}

/// A lease held through the handle; dropping it releases the lease.
pub struct LeaseGuard {
    name: &'static str,
    id: u64,
    lost: watch::Receiver<bool>,
    tx: mpsc::UnboundedSender<Request>,
    released: bool,
}

impl std::fmt::Debug for LeaseGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LeaseGuard").field("name", &self.name).field("id", &self.id).finish_non_exhaustive()
    }
}

impl LeaseGuard {
    pub fn name(&self) -> &'static str {
        self.name
    }

    /// Turns true once another holder took the lease, or it ran out before a renewal landed.
    pub fn lost(&self) -> watch::Receiver<bool> {
        self.lost.clone()
    }

    pub fn is_lost(&self) -> bool {
        *self.lost.borrow()
    }

    /// Releases at once, for the next holder.
    pub async fn release(mut self) -> Result<()> {
        self.released = true;
        let (tx, rx) = oneshot::channel();
        self.tx.send((Op::Release { id: self.id }, Responder::Async(tx))).map_err(|_| gone())?;
        match tokio::time::timeout(RELEASE_LIMIT.saturating_add(MARGIN), rx).await {
            Ok(Ok(reply)) => reply.map(|_| ()),
            Ok(Err(_)) => Err(gone()),
            Err(_) => Err(anyhow::Error::new(timed_out())),
        }
    }

    pub fn release_blocking(mut self) -> Result<()> {
        self.released = true;
        let (tx, rx) = sync_channel(1);
        self.tx.send((Op::Release { id: self.id }, Responder::Blocking(tx))).map_err(|_| gone())?;
        match rx.recv_timeout(RELEASE_LIMIT.saturating_add(MARGIN)) {
            Ok(reply) => reply.map(|_| ()),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Err(anyhow::Error::new(timed_out())),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Err(gone()),
        }
    }
}

impl Drop for LeaseGuard {
    fn drop(&mut self) {
        if !self.released {
            let _ = self.tx.send((Op::Release { id: self.id }, Responder::Nobody));
        }
    }
}

struct Held<S: LeaseStore + Clone + 'static> {
    id: u64,
    lease: HeldLease<S>,
}

type HeldMap<S> = Arc<Mutex<HashMap<&'static str, Held<S>>>>;

fn locked<S: LeaseStore + Clone + 'static>(held: &HeldMap<S>) -> MutexGuard<'_, HashMap<&'static str, Held<S>>> {
    held.lock().unwrap_or_else(PoisonError::into_inner)
}

fn run<S, F>(
    scope: Scope,
    connect: F,
    (rx, own): (mpsc::UnboundedReceiver<Request>, mpsc::WeakUnboundedSender<Request>),
    ready: &SyncSender<std::result::Result<(), String>>,
    done: &SyncSender<()>,
) where
    S: StateStore + LeaseStore + LogSink + Clone + 'static,
    F: FnOnce() -> Result<S> + Send + 'static,
{
    let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(e) => {
            let _ = ready.try_send(Err(format!("its runtime: {e}")));
            return;
        }
    };
    let store = match runtime.block_on(async { connect() }) {
        Ok(store) => store,
        Err(e) => {
            let _ = ready.try_send(Err(format!("{e:#}")));
            return;
        }
    };
    let _ = ready.try_send(Ok(()));
    runtime.block_on(serve(store, scope, rx, own));
    runtime.shutdown_timeout(RELEASE_LIMIT);
    let _ = done.try_send(());
}

async fn serve<S>(store: S, scope: Scope, mut rx: mpsc::UnboundedReceiver<Request>, own: mpsc::WeakUnboundedSender<Request>)
where
    S: StateStore + LeaseStore + LogSink + Clone + 'static,
{
    let held: HeldMap<S> = Arc::new(Mutex::new(HashMap::new()));
    let next = Arc::new(AtomicU64::new(1));
    let mut releasing: Vec<JoinHandle<()>> = Vec::new();
    let mut taking: Vec<JoinHandle<()>> = Vec::new();
    let mut appending: Vec<JoinHandle<()>> = Vec::new();
    while let Some((op, reply)) = rx.recv().await {
        if let Op::Shutdown { by } = &op {
            stop(releasing, appending, taking, &held, *by).await;
            let _ = reply.send(Ok(Answer::Done));
            return;
        }
        let take = matches!(op, Op::Take { .. });
        let append = matches!(op, Op::AppendLogs(_));
        if let Some(task) = dispatch(op, reply, &store, &scope, &held, &next, &own) {
            let tasks = if take {
                &mut taking
            } else if append {
                &mut appending
            } else {
                &mut releasing
            };
            tasks.retain(|task| !task.is_finished());
            tasks.push(task);
        }
    }
    stop(releasing, appending, taking, &held, None).await;
}

/// The takes in flight given up, the releases in flight and every lease held released together,
/// then the log appends in flight given the time left before `by`.
async fn stop<S: LeaseStore + Clone + 'static>(
    releasing: Vec<JoinHandle<()>>,
    appending: Vec<JoinHandle<()>>,
    taking: Vec<JoinHandle<()>>,
    held: &HeldMap<S>,
    by: Option<Instant>,
) {
    for task in &taking {
        task.abort();
    }
    let limit = RELEASE_LIMIT.saturating_add(MARGIN);
    // No lease waits for a log line: when the agent's lease is lost, the process exits within 2 s.
    futures::future::join(finish(releasing, limit), release_all(held)).await;
    let left = by.map_or(limit, |by| by.saturating_duration_since(Instant::now()).min(limit));
    finish(appending, left).await;
}

/// Waits up to `limit` for the tasks still in flight, so a stop cuts none off that can finish.
async fn finish(tasks: Vec<JoinHandle<()>>, limit: Duration) {
    let all = async {
        for task in tasks {
            let _ = task.await;
        }
    };
    let _ = tokio::time::timeout(limit, all).await;
}

/// Releases every lease at once, all within one release limit.
async fn release_all<S: LeaseStore + Clone + 'static>(held: &HeldMap<S>) {
    let all: Vec<Held<S>> = locked(held).drain().map(|(_, h)| h).collect();
    let releases = all.into_iter().map(|h| async move {
        if let Err(e) = h.lease.release().await {
            warn!(error = %e, "a lease was not released; it runs out by itself");
        }
    });
    if tokio::time::timeout(RELEASE_LIMIT.saturating_add(MARGIN), futures::future::join_all(releases)).await.is_err() {
        warn!("the leases were not all released in time; they run out by themselves");
    }
}

/// The current lease of the key's guard, if this process holds it.
fn guarding<S: LeaseStore + Clone + 'static>(held: &HeldMap<S>, key: &StateKey) -> std::result::Result<Lease, anyhow::Error> {
    let name = lease_for(key.as_str()).ok_or_else(|| failed(StoreCode::Malformed, "no lease guards this key"))?;
    locked(held)
        .get(name)
        .map(|h| h.lease.current())
        .ok_or_else(|| failed(StoreCode::LeaseLost, "this process does not hold the key's lease"))
}

async fn bounded<T>(call: impl Future<Output = agent_store::Result<T>>) -> std::result::Result<T, anyhow::Error> {
    tokio::time::timeout(CALL_TIMEOUT, call).await.unwrap_or_else(|_| Err(timed_out())).map_err(anyhow::Error::new)
}

/// Answers from a task of its own, so a slow call holds up no other; if no task can start, the
/// caller sees the thread as gone.
fn answer_later(reply: Responder, work: impl Future<Output = Reply> + Send + 'static) {
    let _ = crate::supervise::try_spawn("store call", async move {
        let _ = reply.send(work.await);
    });
}

/// Takes the lease for a caller; if the caller stopped waiting meanwhile, lets it go again.
async fn take_for<S>(
    reply: Responder,
    (store, scope): (S, Scope),
    (name, wait): (&'static str, Duration),
    held: HeldMap<S>,
    next: Arc<AtomicU64>,
    own: mpsc::WeakUnboundedSender<Request>,
) where
    S: StateStore + LeaseStore + Clone + 'static,
{
    let taken = match holder() {
        Ok(holder) => HeldLease::take(store, scope, name, holder, wait, RENEW_EVERY).await,
        Err(e) => Err(e),
    };
    let lease = match taken {
        Ok(lease) => lease,
        Err(e) => {
            let _ = reply.send(Err(e));
            return;
        }
    };
    let lost = lease.lost();
    let id = next.fetch_add(1, Ordering::Relaxed);
    let Some(tx) = own.upgrade() else {
        // Every handle is gone: no one could hold it.
        let _ = lease.release().await;
        let _ = reply.send(Err(gone()));
        return;
    };
    // A lease of this name held before can no longer be current.
    drop(locked(&held).insert(name, Held { id, lease }));
    // An answer no caller takes drops its `Taken`, which releases the lease.
    let _ = reply.send(Ok(Answer::Lease { taken: Taken { id, tx, kept: false }, lost }));
}

/// Starts `op`; a release's, a log append's or a take's task is returned, for a stop to wait for or
/// give up.
fn dispatch<S>(
    op: Op,
    reply: Responder,
    store: &S,
    scope: &Scope,
    held: &HeldMap<S>,
    next: &Arc<AtomicU64>,
    own: &mpsc::WeakUnboundedSender<Request>,
) -> Option<JoinHandle<()>>
where
    S: StateStore + LeaseStore + LogSink + Clone + 'static,
{
    let (store, scope) = (store.clone(), scope.clone());
    match op {
        Op::Get(key) => answer_later(reply, async move { bounded(store.get(&scope, &key)).await.map(Answer::Item) }),
        Op::Put { key, value, expect } => {
            let lease = guarding(held, &key);
            answer_later(reply, async move {
                let lease = lease?;
                bounded(store.put(&scope, &lease, &key, &value, &expect)).await.map(Answer::Version)
            });
        }
        Op::Delete { key, expect } => {
            let lease = guarding(held, &key);
            answer_later(reply, async move {
                let lease = lease?;
                bounded(store.delete(&scope, &lease, &key, &expect)).await.map(|()| Answer::Done)
            });
        }
        Op::List(prefix) => answer_later(reply, async move { bounded(store.list(&scope, &prefix)).await.map(Answer::Keys) }),
        Op::Take { name, wait } => {
            let task = take_for(reply, (store, scope), (name, wait), Arc::clone(held), Arc::clone(next), own.clone());
            return crate::supervise::try_spawn("store lease", task);
        }
        Op::Release { id } => return release_later(reply, held, id),
        Op::AppendLogs(events) => {
            return crate::supervise::try_spawn("store logs", async move {
                let _ = reply.send(bounded(store.append(&scope, &events)).await.map(|()| Answer::Done));
            });
        }
        Op::Shutdown { .. } => {
            let _ = reply.send(Ok(Answer::Done));
        }
    }
    None
}

/// Releases lease `id` from a task of its own, and answers once it is released.
fn release_later<S: LeaseStore + Clone + 'static>(reply: Responder, held: &HeldMap<S>, id: u64) -> Option<JoinHandle<()>> {
    let found = {
        let mut map = locked(held);
        let name = map.iter().find(|(_, h)| h.id == id).map(|(name, _)| *name);
        name.and_then(|name| map.remove(name))
    };
    crate::supervise::try_spawn("store release", async move {
        let answer = match found {
            Some(h) => h.lease.release().await.map(|()| Answer::Done),
            None => Ok(Answer::Done),
        };
        let _ = reply.send(answer);
    })
}

#[cfg(test)]
mod tests;
