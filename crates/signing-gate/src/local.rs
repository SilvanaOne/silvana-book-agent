//! Keys held in memory and a store in memory, for the reference signer and for tests.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::{Mutex, MutexGuard};

use agent_control::{Network, PartyId, UsageTotals};
use anyhow::{Result, anyhow, bail};
use message_signing::PartyPublicKey;

use crate::gate::{Claim, GateStore, KeyBackend, OrderClaim, Reserved};
use crate::policy::{Usage, UsageSnapshot};
use crate::record::PartyRecord;

#[cfg(any(test, feature = "testkit"))]
pub mod sample;

/// One key a local backend signs with.
pub enum LocalKey {
    P384(p384::ecdsa::SigningKey),
    MlDsa65(Box<fips204::ml_dsa_65::PrivateKey>),
    Quote(k256::ecdsa::SigningKey),
}

impl LocalKey {
    /// A P-384 key from its 48-byte scalar.
    pub fn p384(scalar: &[u8]) -> Result<Self> {
        p384::ecdsa::SigningKey::from_slice(scalar)
            .map(Self::P384)
            .map_err(|_| anyhow!("not a P-384 scalar"))
    }

    /// An ML-DSA-65 key from its 32-byte seed.
    pub fn mldsa65(seed: &[u8; 32]) -> Self {
        use fips204::traits::KeyGen as _;
        let (_, secret) = fips204::ml_dsa_65::KG::keygen_from_seed(seed);
        Self::MlDsa65(Box::new(secret))
    }

    /// A secp256k1 quote key from its 32-byte scalar.
    pub fn quote(scalar: &[u8]) -> Result<Self> {
        k256::ecdsa::SigningKey::from_slice(scalar)
            .map(Self::Quote)
            .map_err(|_| anyhow!("not a secp256k1 scalar"))
    }

    /// The key's public half as an SPKI in hex, as a party record carries it.
    pub fn spki_hex(&self) -> Result<String> {
        use fips204::traits::{SerDes as _, Signer as _};
        use p384::pkcs8::EncodePublicKey as _;
        match self {
            Self::P384(key) => key
                .verifying_key()
                .to_public_key_der()
                .map(|der| hex::encode(der.as_bytes()))
                .map_err(|_| anyhow!("P-384 public key does not encode")),
            Self::MlDsa65(key) => {
                let raw = key.get_public_key().into_bytes();
                match PartyPublicKey::from_ml_dsa_65_raw(&raw)? {
                    PartyPublicKey::MlDsa65(spki) => Ok(hex::encode(spki)),
                    _ => bail!("not an ML-DSA-65 key"),
                }
            }
            Self::Quote(key) => {
                let point = key.verifying_key().to_sec1_point(false);
                atomic_quote::spki_from_point(&hex::encode(point.as_bytes()))
            }
        }
    }
}

/// Keys by reference, as a party record names them.
#[derive(Default)]
pub struct LocalKeys {
    keys: BTreeMap<String, LocalKey>,
}

impl LocalKeys {
    pub fn insert(&mut self, key_ref: impl Into<String>, key: LocalKey) {
        self.keys.insert(key_ref.into(), key);
    }

    pub fn get(&self, key_ref: &str) -> Option<&LocalKey> {
        self.keys.get(key_ref)
    }

    fn p384(&self, key_ref: &str, message: &[u8]) -> Result<Vec<u8>> {
        use p384::ecdsa::signature::Signer as _;
        let Some(LocalKey::P384(key)) = self.keys.get(key_ref) else {
            bail!("no P-384 key {key_ref}");
        };
        let signature: p384::ecdsa::Signature = key.try_sign(message).map_err(|_| anyhow!("P-384 signing failed"))?;
        Ok(signature.to_der().as_bytes().to_vec())
    }

    fn mldsa65(&self, key_ref: &str, message: &[u8]) -> Result<Vec<u8>> {
        use fips204::traits::Signer as _;
        let Some(LocalKey::MlDsa65(key)) = self.keys.get(key_ref) else {
            bail!("no ML-DSA-65 key {key_ref}");
        };
        key.try_sign(message, &[])
            .map(|signature| signature.to_vec())
            .map_err(|e| anyhow!("ML-DSA-65 signing failed: {e}"))
    }

    fn quote(&self, key_ref: &str, canonical: &str) -> Result<Vec<u8>> {
        use k256::ecdsa::signature::Signer as _;
        let Some(LocalKey::Quote(key)) = self.keys.get(key_ref) else {
            bail!("no quote key {key_ref}");
        };
        let signature: k256::ecdsa::Signature = key
            .try_sign(canonical.as_bytes())
            .map_err(|_| anyhow!("quote signing failed"))?;
        Ok(signature.to_der().as_bytes().to_vec())
    }
}

impl KeyBackend for LocalKeys {
    fn sign_p384(&self, key_ref: &str, message: &[u8]) -> impl Future<Output = Result<Vec<u8>>> + Send {
        std::future::ready(self.p384(key_ref, message))
    }

    fn sign_mldsa65(
        &self,
        key_ref: &str,
        _public_key: &PartyPublicKey,
        message: &[u8],
    ) -> impl Future<Output = Result<Vec<u8>>> + Send {
        std::future::ready(self.mldsa65(key_ref, message))
    }

    fn sign_quote(&self, key_ref: &str, canonical: &str) -> impl Future<Output = Result<Vec<u8>>> + Send {
        std::future::ready(self.quote(key_ref, canonical))
    }
}

struct UsageEntry {
    request_id: [u8; 16],
    at_micros: i64,
    usage: Usage,
}

#[derive(Default)]
struct PartyUsage {
    version: u64,
    entries: Vec<UsageEntry>,
}

/// A claimed request: its body's digest and, once finished, its response; a retryable claim
/// failed before its answer, and its body may run again.
struct Claimed {
    body_sha384: [u8; 48],
    response: Option<Vec<u8>>,
    at_micros: i64,
    retryable: bool,
}

/// How long claims and signed-transaction records are kept.
pub const KEEP_SECS: i64 = 86_400;

#[derive(Default)]
struct Inner {
    records: BTreeMap<String, PartyRecord>,
    claims: BTreeMap<(String, [u8; 16]), Claimed>,
    usage: BTreeMap<String, PartyUsage>,
    transactions: BTreeMap<(String, String), i64>,
    orders: BTreeMap<(String, [u8; 16]), Vec<u8>>,
    ceremonies: BTreeMap<(String, String), Vec<u8>>,
}

/// Whether a use at `at` still counts at `now` in a window of `window_secs`.
fn in_window(at: i64, now: i64, window_secs: i64) -> bool {
    match (now.checked_sub(at), window_secs.checked_mul(1_000_000)) {
        (Some(age), Some(window)) => age < window,
        _ => false,
    }
}

/// Every store table in memory.
#[derive(Default)]
pub struct MemoryStore {
    inner: Mutex<Inner>,
}

impl MemoryStore {
    fn lock(&self) -> Result<MutexGuard<'_, Inner>> {
        self.inner.lock().map_err(|_| anyhow!("the store lock is poisoned"))
    }

    /// Adds or replaces a party's record.
    pub fn put_record(&self, record: PartyRecord) -> Result<()> {
        let mut inner = self.lock()?;
        inner.records.insert(record.party_id.clone(), record);
        Ok(())
    }

    /// A kept ceremony request, by its SHA-256 in hex.
    pub fn ceremony(&self, party: &PartyId, request_sha256: &str) -> Result<Option<Vec<u8>>> {
        let inner = self.lock()?;
        Ok(inner
            .ceremonies
            .get(&(party.as_str().to_owned(), request_sha256.to_owned()))
            .cloned())
    }

    fn snapshot(&self, party: &PartyId, now: i64) -> Result<(UsageSnapshot, u64)> {
        let inner = self.lock()?;
        let Some(usage) = inner.usage.get(party.as_str()) else {
            return Ok((UsageSnapshot::default(), 0));
        };
        let mut snapshot = UsageSnapshot {
            totals: UsageTotals::new(),
            counts: BTreeMap::new(),
        };
        let day = agent_control::policy::eval::USAGE_WINDOW_SECS;
        for entry in &usage.entries {
            if in_window(entry.at_micros, now, day) {
                for delta in &entry.usage.amounts {
                    snapshot.totals.insert(delta.bucket, &delta.instrument, delta.amount);
                }
            }
            for counter in &entry.usage.counts {
                if in_window(entry.at_micros, now, counter.window_secs()) {
                    let count = snapshot.counts.entry(*counter).or_insert(0);
                    *count = count.saturating_add(1);
                }
            }
        }
        Ok((snapshot, usage.version))
    }
}

impl GateStore for MemoryStore {
    fn party_record(
        &self,
        network: Network,
        party: &PartyId,
    ) -> impl Future<Output = Result<Option<PartyRecord>>> + Send {
        let found = self.lock().map(|inner| {
            inner
                .records
                .get(party.as_str())
                .filter(|record| record.network().ok() == Some(network))
                .cloned()
        });
        std::future::ready(found)
    }

    fn claim(
        &self,
        party: &PartyId,
        request_id: [u8; 16],
        body_sha384: [u8; 48],
        now_micros: i64,
    ) -> impl Future<Output = Result<Claim>> + Send {
        let claimed = self.lock().map(|mut inner| {
            inner.claims.retain(|_, c| in_window(c.at_micros, now_micros, KEEP_SECS));
            let key = (party.as_str().to_owned(), request_id);
            match inner.claims.get_mut(&key) {
                Some(claimed) if claimed.body_sha384 == body_sha384 && claimed.retryable => {
                    claimed.retryable = false;
                    claimed.at_micros = now_micros;
                    Claim::New
                }
                Some(claimed) if claimed.body_sha384 == body_sha384 => {
                    Claim::Same(claimed.response.clone())
                }
                Some(_) => Claim::Other,
                None => {
                    inner.claims.insert(
                        key,
                        Claimed {
                            body_sha384,
                            response: None,
                            at_micros: now_micros,
                            retryable: false,
                        },
                    );
                    Claim::New
                }
            }
        });
        std::future::ready(claimed)
    }

    fn unclaim(&self, party: &PartyId, request_id: [u8; 16]) -> impl Future<Output = Result<()>> + Send {
        let done = self.lock().map(|mut inner| {
            if let Some(claimed) = inner.claims.get_mut(&(party.as_str().to_owned(), request_id)) {
                claimed.retryable = true;
            }
        });
        std::future::ready(done)
    }

    fn finish(
        &self,
        party: &PartyId,
        request_id: [u8; 16],
        response: &[u8],
    ) -> impl Future<Output = Result<()>> + Send {
        let done = self.lock().and_then(|mut inner| {
            match inner.claims.get_mut(&(party.as_str().to_owned(), request_id)) {
                Some(claimed) => {
                    claimed.response = Some(response.to_vec());
                    Ok(())
                }
                None => Err(anyhow!("no claim to finish")),
            }
        });
        std::future::ready(done)
    }

    fn usage(
        &self,
        party: &PartyId,
        now_micros: i64,
    ) -> impl Future<Output = Result<(UsageSnapshot, u64)>> + Send {
        std::future::ready(self.snapshot(party, now_micros))
    }

    fn reserve(
        &self,
        party: &PartyId,
        request_id: [u8; 16],
        version: u64,
        usage: &Usage,
        now_micros: i64,
    ) -> impl Future<Output = Result<Reserved>> + Send {
        let reserved = self.lock().and_then(|mut inner| {
            let entry = inner.usage.entry(party.as_str().to_owned()).or_default();
            if entry.version != version {
                return Ok(Reserved::Stale);
            }
            let day = agent_control::policy::eval::USAGE_WINDOW_SECS;
            entry.entries.retain(|e| in_window(e.at_micros, now_micros, day));
            entry.entries.push(UsageEntry {
                request_id,
                at_micros: now_micros,
                usage: usage.clone(),
            });
            entry.version = entry
                .version
                .checked_add(1)
                .ok_or_else(|| anyhow!("usage version overflows"))?;
            Ok(Reserved::Done)
        });
        std::future::ready(reserved)
    }

    fn release(
        &self,
        party: &PartyId,
        request_id: [u8; 16],
        _usage: &Usage,
        _reserved_at_micros: i64,
    ) -> impl Future<Output = Result<()>> + Send {
        let done = self.lock().and_then(|mut inner| {
            if let Some(entry) = inner.usage.get_mut(party.as_str()) {
                entry.entries.retain(|e| e.request_id != request_id);
                entry.version = entry
                    .version
                    .checked_add(1)
                    .ok_or_else(|| anyhow!("usage version overflows"))?;
            }
            Ok(())
        });
        std::future::ready(done)
    }

    fn claim_order(
        &self,
        party: &PartyId,
        order_id: [u8; 16],
        transaction_hash: &[u8],
        _now_micros: i64,
    ) -> impl Future<Output = Result<OrderClaim>> + Send {
        let claimed = self.lock().map(|mut inner| {
            let key = (party.as_str().to_owned(), order_id);
            match inner.orders.get(&key) {
                Some(hash) if hash == transaction_hash => OrderClaim::Same,
                Some(_) => OrderClaim::Used,
                None => {
                    inner.orders.insert(key, transaction_hash.to_vec());
                    OrderClaim::New
                }
            }
        });
        std::future::ready(claimed)
    }

    fn signed_transaction(
        &self,
        party: &PartyId,
        transaction_id: &str,
        now_micros: i64,
    ) -> impl Future<Output = Result<()>> + Send {
        let done = self.lock().map(|mut inner| {
            inner.transactions.retain(|_, at| in_window(*at, now_micros, KEEP_SECS));
            inner
                .transactions
                .insert((party.as_str().to_owned(), transaction_id.to_owned()), now_micros);
        });
        std::future::ready(done)
    }

    fn transaction_signed_at(
        &self,
        party: &PartyId,
        transaction_id: &str,
    ) -> impl Future<Output = Result<Option<i64>>> + Send {
        let found = self.lock().map(|inner| {
            inner
                .transactions
                .get(&(party.as_str().to_owned(), transaction_id.to_owned()))
                .copied()
        });
        std::future::ready(found)
    }

    fn put_ceremony(
        &self,
        party: &PartyId,
        request_sha256: &str,
        request_json: &[u8],
        _now_micros: i64,
    ) -> impl Future<Output = Result<()>> + Send {
        let done = self.lock().map(|mut inner| {
            inner.ceremonies.insert(
                (party.as_str().to_owned(), request_sha256.to_owned()),
                request_json.to_vec(),
            );
        });
        std::future::ready(done)
    }
}

/// A fixed clock.
#[derive(Clone, Copy, Debug)]
pub struct FixedClock(pub i64);

impl crate::gate::Clock for FixedClock {
    fn now_micros(&self) -> Option<i64> {
        Some(self.0)
    }
}
