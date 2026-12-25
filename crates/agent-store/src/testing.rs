//! The checks every backend must pass. `make` returns a new handle to one shared store, as two
//! hosts would see it. Each check keeps to its own keys and lease names under the run's prefix.

use crate::error::{Result, StoreCode};
use crate::names::{Holder, LeaseName, Scope, StateKey, Version, check_prefix};
use crate::store::{Expect, Lease, LeaseStore, StateStore};
use crate::{MAX_KEY, MAX_LIST, MAX_VALUE};

/// What a backend can show.
#[derive(Clone, Copy, Debug)]
pub struct Caps {
    /// Leases end by time (a table), not only by release (a file lock).
    pub lease_expiry: bool,
    /// Takes the list limit's 10,001 writes quickly enough to check it.
    pub bulk: bool,
}

/// Where the checks run: a scope the store serves, maybe a second one, and a run name that
/// keeps one run's keys and leases apart from another's.
#[derive(Clone, Debug)]
pub struct Ground {
    main: Scope,
    other: Option<Scope>,
    run: String,
}

impl Ground {
    /// Two scopes of the suite's own, for a store that serves any scope.
    pub fn new(run: &str) -> std::result::Result<Self, String> {
        let main = Scope::new("devnet", "conformance-main::1220aa").map_err(|e| e.to_string())?;
        let other = Scope::new("devnet", "conformance-other::1220aa").map_err(|e| e.to_string())?;
        Self::with(main, Some(other), run)
    }

    /// The scopes a store serves; without a second one the checks across scopes are skipped.
    /// `run`: 1 to 12 of a-z and 0-9.
    pub fn with(main: Scope, other: Option<Scope>, run: &str) -> std::result::Result<Self, String> {
        let ok = (1..=12).contains(&run.len()) && run.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
        if !ok {
            return Err(format!("run name {run:?}"));
        }
        Ok(Self { main, other, run: run.to_string() })
    }
}

/// The ttl the checks ask for.
const TTL_MS: i64 = 60_000;
/// A fixed start, so a backend that keeps times sees sane values.
const T0: i64 = 1_766_000_000_000;

type Check = std::result::Result<(), String>;

/// One check's names.
struct Case<'a> {
    ground: &'a Ground,
    name: &'static str,
}

impl Case<'_> {
    fn scope(&self) -> &Scope {
        &self.ground.main
    }

    fn prefix(&self) -> String {
        format!("{}/{}/", self.ground.run, self.name)
    }

    fn key(&self, k: &str) -> std::result::Result<StateKey, String> {
        StateKey::new(&format!("{}{k}", self.prefix())).map_err(|e| e.to_string())
    }

    fn lease(&self, n: &str) -> std::result::Result<LeaseName, String> {
        LeaseName::new(&format!("{}-{n}", self.ground.run)).map_err(|e| e.to_string())
    }

    fn holder(&self, n: &str) -> std::result::Result<Holder, String> {
        Holder::new(&format!("{}-{}-{n}", self.ground.run, self.name), "boot-1").map_err(|e| e.to_string())
    }
}

/// Runs every check; the name and details of each that failed.
pub async fn conformance<S, F>(make: F, caps: Caps, ground: &Ground) -> Vec<String>
where
    S: StateStore + LeaseStore,
    F: Fn() -> S,
{
    let case = |name| Case { ground, name };
    let mut failures = Vec::new();
    let mut note = |name: &str, r: Check| {
        if let Err(e) = r {
            failures.push(format!("{name}: {e}"));
        }
    };
    note("names", names());
    note("fresh", fresh(&case("fresh"), &make()).await);
    note("versions", versions(&case("versions"), &make()).await);
    note("deletes", deletes(&case("deletes"), &make()).await);
    note("listing", listing(&case("listing"), &make()).await);
    note("scopes", scopes(&case("scopes"), &make()).await);
    note("sizes", sizes(&case("sizes"), &make()).await);
    note("leases", leases(&case("leases"), &make(), &make()).await);
    note("fencing", fencing(&case("fencing"), &make()).await);
    note("nesting", nesting(&case("nesting"), &make()).await);
    note("same bytes", same_bytes(&case("samebytes"), &make()).await);
    note("released", released(&case("released"), &make(), &make()).await);
    if caps.lease_expiry {
        note("expiry", expiry(&case("expiry"), &make(), &make()).await);
    }
    if caps.bulk {
        note("bulk", bulk(&case("bulk"), &make()).await);
    }
    failures
}

fn ok<T>(what: &str, r: Result<T>) -> std::result::Result<T, String> {
    r.map_err(|e| format!("{what}: {e}"))
}

fn refused<T: std::fmt::Debug>(what: &str, r: Result<T>, code: StoreCode) -> Check {
    match r {
        Err(e) if e.code() == code => Ok(()),
        Err(e) => Err(format!("{what}: {e}, wanted {code}")),
        Ok(v) => Err(format!("{what}: {v:?}, wanted {code}")),
    }
}

fn same<T: PartialEq + std::fmt::Debug>(what: &str, have: T, want: T) -> Check {
    if have == want { Ok(()) } else { Err(format!("{what}: {have:?}, wanted {want:?}")) }
}

async fn lease_for<S: LeaseStore>(c: &Case<'_>, store: &S, scope: &Scope) -> std::result::Result<Lease, String> {
    ok("acquire", store.acquire(scope, &c.lease(c.name)?, &c.holder("a")?, T0, TTL_MS).await)
}

fn names() -> Check {
    for bad in ["", "/a", "a/", "a//b", "../a", "a/./b", "a/..", "A", "a b", "a\\b", "a:b"] {
        refused(bad, StateKey::new(bad), StoreCode::Malformed)?;
    }
    let long = "a".repeat(MAX_KEY);
    for good in ["agent-state.json", "control/head.json", "a_b/c-d.e", long.as_str()] {
        ok(good, StateKey::new(good))?;
    }
    refused("201 bytes", StateKey::new(&"a".repeat(MAX_KEY.saturating_add(1))), StoreCode::Malformed)?;
    refused("network", Scope::new("DEVNET", "p::1"), StoreCode::Malformed)?;
    refused("empty party", Scope::new("devnet", ""), StoreCode::Malformed)?;
    refused("party with /", Scope::new("devnet", "p/x::1"), StoreCode::Malformed)?;
    refused("party with #", Scope::new("devnet", "p#x::1"), StoreCode::Malformed)?;
    refused("party ..", Scope::new("devnet", ".."), StoreCode::Malformed)?;
    refused("party .", Scope::new("devnet", "."), StoreCode::Malformed)?;
    refused("version", Version::new(""), StoreCode::Malformed)?;
    refused("holder", Holder::new("i", ""), StoreCode::Malformed)?;
    refused("lease name", LeaseName::new("Agent"), StoreCode::Malformed)?;
    refused("long lease name", LeaseName::new(&"a".repeat(33)), StoreCode::Malformed)?;
    for good in ["", "control/", "control/he"] {
        ok(good, check_prefix(good))?;
    }
    for bad in ["/", "../", "a//", "A"] {
        refused(bad, check_prefix(bad), StoreCode::Malformed)?;
    }
    Ok(())
}

async fn fresh<S: StateStore>(c: &Case<'_>, store: &S) -> Check {
    same("get", ok("get", store.get(c.scope(), &c.key("agent-state.json")?).await)?, None)?;
    same("list", ok("list", store.list(c.scope(), &c.prefix()).await)?, Vec::new())
}

async fn versions<S: StateStore + LeaseStore>(c: &Case<'_>, store: &S) -> Check {
    let s = c.scope();
    let l = lease_for(c, store, s).await?;
    let k = c.key("control/head.json")?;
    let v1 = ok("put absent", store.put(s, &l, &k, b"one", &Expect::Absent).await)?;
    let got = ok("get", store.get(s, &k).await)?.ok_or("get: nothing after put")?;
    same("value", got.value.as_slice(), b"one".as_slice())?;
    same("version", &got.version, &v1)?;
    refused("put absent again", store.put(s, &l, &k, b"x", &Expect::Absent).await, StoreCode::Conflict)?;
    let v2 = ok("put at v1", store.put(s, &l, &k, b"two", &Expect::Version(v1.clone())).await)?;
    if v2 == v1 {
        return Err("a new value kept its version".into());
    }
    refused("put at stale v1", store.put(s, &l, &k, b"x", &Expect::Version(v1)).await, StoreCode::Conflict)?;
    let got = ok("get", store.get(s, &k).await)?.ok_or("get: nothing")?;
    same("value after a refused put", got.value.as_slice(), b"two".as_slice())?;
    let v3 = ok("put any", store.put(s, &l, &k, b"three", &Expect::Any).await)?;
    let got = ok("get", store.get(s, &k).await)?.ok_or("get: nothing")?;
    same("value", got.value.as_slice(), b"three".as_slice())?;
    same("version", got.version, v3)?;
    ok("release", store.release(s, &l).await)
}

async fn deletes<S: StateStore + LeaseStore>(c: &Case<'_>, store: &S) -> Check {
    let s = c.scope();
    let l = lease_for(c, store, s).await?;
    let k = c.key("control/pending.json")?;
    let v1 = ok("put", store.put(s, &l, &k, b"one", &Expect::Absent).await)?;
    let v2 = ok("put", store.put(s, &l, &k, b"two", &Expect::Any).await)?;
    refused("delete at stale", store.delete(s, &l, &k, &Expect::Version(v1.clone())).await, StoreCode::Conflict)?;
    refused("delete absent", store.delete(s, &l, &k, &Expect::Absent).await, StoreCode::Conflict)?;
    ok("delete at current", store.delete(s, &l, &k, &Expect::Version(v2)).await)?;
    same("get after delete", ok("get", store.get(s, &k).await)?, None)?;
    ok("delete missing, any", store.delete(s, &l, &k, &Expect::Any).await)?;
    ok("delete missing, absent", store.delete(s, &l, &k, &Expect::Absent).await)?;
    refused("delete missing at a version", store.delete(s, &l, &k, &Expect::Version(v1)).await, StoreCode::Conflict)?;
    ok("release", store.release(s, &l).await)
}

async fn listing<S: StateStore + LeaseStore>(c: &Case<'_>, store: &S) -> Check {
    let s = c.scope();
    let l = lease_for(c, store, s).await?;
    for k in ["control/pending.json", "agent-state.json", "control/head.json", "control-x/y.json"] {
        ok("put", store.put(s, &l, &c.key(k)?, k.as_bytes(), &Expect::Any).await)?;
    }
    let p = c.prefix();
    let names = |keys: Vec<StateKey>| keys.iter().map(|k| k.as_str().to_string()).collect::<Vec<_>>();
    same(
        "list control/",
        names(ok("list", store.list(s, &format!("{p}control/")).await)?),
        vec![format!("{p}control/head.json"), format!("{p}control/pending.json")],
    )?;
    same(
        "list con, a prefix without /",
        names(ok("list", store.list(s, &format!("{p}con")).await)?),
        vec![format!("{p}control-x/y.json"), format!("{p}control/head.json"), format!("{p}control/pending.json")],
    )?;
    let all = names(ok("list", store.list(s, &p).await)?);
    same("list all", all.len(), 4)?;
    let mut sorted = all.clone();
    sorted.sort();
    same("sorted", all, sorted)?;
    refused("bad prefix", store.list(s, "a//").await, StoreCode::Malformed)?;
    if let Some(other) = &c.ground.other {
        same("another scope", ok("list", store.list(other, &p).await)?, Vec::new())?;
    }
    ok("release", store.release(s, &l).await)
}

async fn scopes<S: StateStore + LeaseStore>(c: &Case<'_>, store: &S) -> Check {
    let Some(b) = &c.ground.other else {
        return Ok(());
    };
    let a = c.scope();
    let la = lease_for(c, store, a).await?;
    let lb = ok("another holder takes the name in b", store.acquire(b, &c.lease(c.name)?, &c.holder("b")?, T0, TTL_MS).await)?;
    let k = c.key("agent-state.json")?;
    ok("put a", store.put(a, &la, &k, b"a", &Expect::Absent).await)?;
    ok("put b", store.put(b, &lb, &k, b"b", &Expect::Absent).await)?;
    let got = ok("get a", store.get(a, &k).await)?.ok_or("get a: nothing")?;
    same("a's value", got.value.as_slice(), b"a".as_slice())?;
    refused("a's lease in b", store.put(b, &la, &k, b"x", &Expect::Any).await, StoreCode::LeaseLost)?;
    let foreign = Lease { generation: la.generation.saturating_add(lb.generation), ..lb.clone() };
    refused("a foreign generation in b", store.put(b, &foreign, &k, b"x", &Expect::Any).await, StoreCode::LeaseLost)?;
    ok("release a", store.release(a, &la).await)?;
    ok("release b", store.release(b, &lb).await)
}

async fn sizes<S: StateStore + LeaseStore>(c: &Case<'_>, store: &S) -> Check {
    let s = c.scope();
    let l = lease_for(c, store, s).await?;
    let k = c.key("agent-state.json")?;
    let big: Vec<u8> = (0..MAX_VALUE).map(|i| u8::try_from(i % 251).unwrap_or(0)).collect();
    ok("put the largest value", store.put(s, &l, &k, &big, &Expect::Absent).await)?;
    let got = ok("get", store.get(s, &k).await)?.ok_or("get: nothing")?;
    if got.value != big {
        return Err("the largest value came back changed".into());
    }
    let mut over = big;
    over.push(0);
    refused("one byte over", store.put(s, &l, &k, &over, &Expect::Any).await, StoreCode::TooLarge)?;
    ok("put empty", store.put(s, &l, &k, b"", &Expect::Any).await)?;
    let got = ok("get", store.get(s, &k).await)?.ok_or("get: nothing after an empty put")?;
    same("empty value", got.value.len(), 0)?;
    ok("release", store.release(s, &l).await)
}

async fn leases<S: StateStore + LeaseStore>(c: &Case<'_>, a: &S, b: &S) -> Check {
    let s = c.scope();
    let n = c.lease("leases")?;
    let (ha, hb) = (c.holder("a")?, c.holder("b")?);
    let x = c.key("x")?;
    let la = ok("a acquires", a.acquire(s, &n, &ha, T0, TTL_MS).await)?;
    let again = ok("a acquires again", a.acquire(s, &n, &ha, T0, TTL_MS).await)?;
    same("the same holder's generation", again.generation, la.generation)?;
    refused("b while a holds it", b.acquire(s, &n, &hb, T0, TTL_MS).await, StoreCode::LeaseHeld)?;
    let la = ok("a renews", a.renew(s, &la, T0, TTL_MS).await)?;
    let foreign = Lease { holder: hb.clone(), ..la.clone() };
    refused("b writes with a's generation", b.put(s, &foreign, &x, b"x", &Expect::Any).await, StoreCode::LeaseLost)?;
    ok("a writes", a.put(s, &la, &x, b"a", &Expect::Any).await)?;
    ok("a releases", a.release(s, &la).await)?;
    let lb = ok("b acquires after the release", b.acquire(s, &n, &hb, T0, TTL_MS).await)?;
    if lb.generation <= la.generation {
        return Err(format!("generation went from {} to {}", la.generation, lb.generation));
    }
    refused("a writes after losing it", a.put(s, &la, &x, b"a2", &Expect::Any).await, StoreCode::LeaseLost)?;
    refused("a renews after losing it", a.renew(s, &la, T0, TTL_MS).await, StoreCode::LeaseLost)?;
    refused("a releases after losing it", a.release(s, &la).await, StoreCode::LeaseLost)?;
    ok("b writes", b.put(s, &lb, &x, b"b", &Expect::Any).await)?;
    let got = ok("get", b.get(s, &x).await)?.ok_or("get: nothing")?;
    same("the value is b's", got.value.as_slice(), b"b".as_slice())?;
    let other = ok("a takes another name meanwhile", a.acquire(s, &c.lease("ctl")?, &ha, T0, TTL_MS).await)?;
    ok("a writes with that lease", a.put(s, &other, &c.key("control/head.json")?, b"h", &Expect::Any).await)?;
    let as_n = Lease { name: n.clone(), ..other.clone() };
    refused("a's lease under a name b holds", a.put(s, &as_n, &x, b"x", &Expect::Any).await, StoreCode::LeaseLost)?;
    ok("a releases it", a.release(s, &other).await)?;
    ok("b releases", b.release(s, &lb).await)
}

async fn fencing<S: StateStore + LeaseStore>(c: &Case<'_>, store: &S) -> Check {
    let s = c.scope();
    let never = Lease { name: c.lease("never")?, holder: c.holder("z")?, generation: 99, expires_ms: T0 };
    let x = c.key("x")?;
    refused("a write without any lease", store.put(s, &never, &x, b"x", &Expect::Any).await, StoreCode::LeaseLost)?;
    refused("a delete without any lease", store.delete(s, &never, &x, &Expect::Any).await, StoreCode::LeaseLost)?;
    refused("a bad ttl", store.acquire(s, &c.lease("fencing")?, &c.holder("a")?, T0, 0).await, StoreCode::Malformed)
}

async fn expiry<S: StateStore + LeaseStore>(c: &Case<'_>, a: &S, b: &S) -> Check {
    let s = c.scope();
    let n = c.lease("expiry")?;
    let (ha, hb) = (c.holder("a")?, c.holder("b")?);
    let la = ok("a acquires", a.acquire(s, &n, &ha, T0, 1_000).await)?;
    refused("b before the end", b.acquire(s, &n, &hb, T0.saturating_add(999), TTL_MS).await, StoreCode::LeaseHeld)?;
    let lb = ok("b at the end", b.acquire(s, &n, &hb, T0.saturating_add(1_000), TTL_MS).await)?;
    if lb.generation <= la.generation {
        return Err("a taken-over lease kept its generation".into());
    }
    refused("a writes after the takeover", a.put(s, &la, &c.key("x")?, b"a", &Expect::Any).await, StoreCode::LeaseLost)?;
    refused("a renews after the takeover", a.renew(s, &la, T0, TTL_MS).await, StoreCode::LeaseLost)?;
    let lb2 = ok("b renews late but unopposed", b.renew(s, &lb, T0.saturating_add(120_000), TTL_MS).await)?;
    same("renewal keeps the generation", lb2.generation, lb.generation)?;
    ok("b releases", b.release(s, &lb2).await)
}

async fn nesting<S: StateStore + LeaseStore>(c: &Case<'_>, store: &S) -> Check {
    let s = c.scope();
    let l = lease_for(c, store, s).await?;
    let (outer, inner) = (c.key("a")?, c.key("a/b")?);
    ok("put a", store.put(s, &l, &outer, b"outer", &Expect::Absent).await)?;
    ok("put a/b", store.put(s, &l, &inner, b"inner", &Expect::Absent).await)?;
    let got = ok("get a", store.get(s, &outer).await)?.ok_or("get a: nothing")?;
    same("a's value", got.value.as_slice(), b"outer".as_slice())?;
    let got = ok("get a/b", store.get(s, &inner).await)?.ok_or("get a/b: nothing")?;
    same("a/b's value", got.value.as_slice(), b"inner".as_slice())?;
    let names = |keys: Vec<StateKey>| keys.iter().map(|k| k.as_str().to_string()).collect::<Vec<_>>();
    let (o, i) = (outer.as_str().to_string(), inner.as_str().to_string());
    same("list a", names(ok("list", store.list(s, &o).await)?), vec![o.clone(), i.clone()])?;
    same("list a/", names(ok("list", store.list(s, &format!("{o}/")).await)?), vec![i])?;
    ok("delete a", store.delete(s, &l, &outer, &Expect::Any).await)?;
    same("a/b once a is gone", ok("get", store.get(s, &inner).await)?.map(|i| i.value), Some(b"inner".to_vec()))?;
    ok("release", store.release(s, &l).await)
}

async fn same_bytes<S: StateStore + LeaseStore>(c: &Case<'_>, store: &S) -> Check {
    let s = c.scope();
    let l = lease_for(c, store, s).await?;
    let k = c.key("x")?;
    let v1 = ok("put", store.put(s, &l, &k, b"same", &Expect::Absent).await)?;
    let v2 = ok("put the same bytes at v1", store.put(s, &l, &k, b"same", &Expect::Version(v1)).await)?;
    ok("put new bytes at the version it gave", store.put(s, &l, &k, b"new", &Expect::Version(v2)).await)?;
    ok("release", store.release(s, &l).await)
}

async fn released<S: StateStore + LeaseStore>(c: &Case<'_>, a: &S, b: &S) -> Check {
    let s = c.scope();
    let n = c.lease("released")?;
    let (ha, hb) = (c.holder("a")?, c.holder("b")?);
    let k = c.key("x")?;
    let la = ok("a acquires", a.acquire(s, &n, &ha, T0, TTL_MS).await)?;
    ok("a writes", a.put(s, &la, &k, b"a", &Expect::Any).await)?;
    ok("a releases", a.release(s, &la).await)?;
    refused("a renews after its release", a.renew(s, &la, T0, TTL_MS).await, StoreCode::LeaseLost)?;
    refused("a writes after its release", a.put(s, &la, &k, b"a2", &Expect::Any).await, StoreCode::LeaseLost)?;
    refused("a deletes after its release", a.delete(s, &la, &k, &Expect::Any).await, StoreCode::LeaseLost)?;
    let lb = ok("b acquires at once", b.acquire(s, &n, &hb, T0, TTL_MS).await)?;
    if lb.generation <= la.generation {
        return Err(format!("generation went from {} to {}", la.generation, lb.generation));
    }
    ok("b releases", b.release(s, &lb).await)?;
    let again = ok("b takes it again", b.acquire(s, &n, &hb, T0, TTL_MS).await)?;
    if again.generation <= lb.generation {
        return Err(format!("taken again by its holder, generation went from {} to {}", lb.generation, again.generation));
    }
    refused("b's released lease writes", b.put(s, &lb, &k, b"b", &Expect::Any).await, StoreCode::LeaseLost)?;
    ok("b releases again", b.release(s, &again).await)
}

async fn bulk<S: StateStore + LeaseStore>(c: &Case<'_>, store: &S) -> Check {
    let s = c.scope();
    let l = lease_for(c, store, s).await?;
    for i in 0..MAX_LIST {
        ok("put", store.put(s, &l, &c.key(&format!("k{i}"))?, b"", &Expect::Any).await)?;
    }
    same("list at the limit", ok("list", store.list(s, &c.prefix()).await)?.len(), MAX_LIST)?;
    ok("put one more", store.put(s, &l, &c.key("over")?, b"", &Expect::Any).await)?;
    refused("list past the limit", store.list(s, &c.prefix()).await, StoreCode::TooLarge)?;
    ok("release", store.release(s, &l).await)
}

/// A token ring's seed for tests: one name gives one seed within a process, and another in every run.
#[cfg(feature = "token")]
#[derive(Clone)]
pub struct TestRing {
    seed: [u8; 32],
}

#[cfg(feature = "token")]
impl TestRing {
    /// The seed of the test ring `name`.
    pub fn new(name: &str) -> Self {
        Self {
            seed: test_keys::seed32(format!("agent_store.testing.test_ring.{name}")),
        }
    }

    /// The seed, for code that takes one.
    pub fn seed(&self) -> [u8; 32] {
        self.seed
    }

    /// The entry `<ring>=<pin>` that checks this seed's tokens as ring `ring_id`.
    pub fn entry(&self, ring_id: &str) -> anyhow::Result<String> {
        crate::token::ring_entry(&self.seed, ring_id)
    }

    /// A ring of this seed alone, as ring `ring_id`.
    pub fn ring(&self, ring_id: &str) -> anyhow::Result<crate::token::Ring> {
        crate::token::Ring::parse(&self.entry(ring_id)?)
    }

    /// A token this seed signs.
    pub fn mint(&self, token: &crate::token::Mint<'_>) -> anyhow::Result<String> {
        crate::token::mint(&self.seed, token)
    }
}
