//! Keys for tests, made at run time from one seed per process: `TEST_KEY_SEED` (64 hex digits)
//! when it is set, else 32 bytes from the OS. A panic prints the seed, so a run can be repeated.

#![forbid(unsafe_code)]
#![allow(clippy::panic, reason = "only tests use this crate, and a panic stops the test")]
#![cfg_attr(test, allow(clippy::disallowed_methods, reason = "a test that fails only stops the test"))]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing, clippy::string_slice, clippy::arithmetic_side_effects, clippy::dbg_macro, clippy::print_stdout, clippy::disallowed_methods))]

use std::cell::Cell;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

use sha2::{Digest, Sha256};

/// The variable that fixes the run seed, so that a run's keys can be made again.
pub const SEED_ENV: &str = "TEST_KEY_SEED";

const DOMAIN: &[u8] = b"silvana-test-keys/v1";
const LABELLED: &[u8] = b"label";
const FRESH: &[u8] = b"fresh";
#[cfg(any(feature = "p256", feature = "p384", feature = "k256"))]
const RETRIED: &[u8] = b"retry";
/// Most candidates a typed helper draws for one label before it gives up.
#[cfg(any(feature = "p256", feature = "p384", feature = "k256"))]
const MAX_ATTEMPTS: u32 = 64;

static RUN_SEED: OnceLock<[u8; 32]> = OnceLock::new();
static HOOK: OnceLock<()> = OnceLock::new();
static FRESH_CALLS: AtomicU64 = AtomicU64::new(0);

thread_local! {
    static SEED_SHOWN: Cell<bool> = const { Cell::new(false) };
}

/// This process's seed: [`SEED_ENV`] when it is set and not empty, else 32 bytes from the OS,
/// read once. Panics when [`SEED_ENV`] is not 64 hex digits or the OS gives no random bytes.
pub fn run_seed() -> [u8; 32] {
    let seed = *RUN_SEED.get_or_init(read_seed);
    install_hook(seed);
    seed
}

/// `N` bytes for `label`: the same label and length give the same bytes within a run.
pub fn bytes<const N: usize>(label: impl AsRef<[u8]>) -> [u8; N] {
    derive(LABELLED, &[label.as_ref()])
}

/// The 32 bytes of `label`, which the typed helpers start from: `bytes::<32>(label)`.
pub fn seed32(label: impl AsRef<[u8]>) -> [u8; 32] {
    bytes(label)
}

/// `N` new bytes on every call, for a key that no other code has to make again.
pub fn fresh<const N: usize>() -> [u8; N] {
    let call = FRESH_CALLS.fetch_add(1, Ordering::Relaxed);
    derive(FRESH, &[&call.to_be_bytes()])
}

/// Not a key: `dummy:<tag>/` repeated to `N` bytes, the same in every run, for code that
/// only hashes bytes or checks their length. Panics when the tag does not fit in `N` bytes.
pub fn dummy<const N: usize>(tag: &str) -> [u8; N] {
    let pattern = format!("dummy:{tag}/");
    assert!(pattern.len() <= N, "test-keys: the dummy tag {tag:?} does not fit in {N} bytes");
    let mut out = [0u8; N];
    for (byte, from) in out.iter_mut().zip(pattern.bytes().cycle()) {
        *byte = from;
    }
    out
}

/// The variable and value that give a child process this run's keys.
pub fn child_env() -> (&'static str, String) {
    (SEED_ENV, hex::encode(run_seed()))
}

fn read_seed() -> [u8; 32] {
    let mut seed = [0u8; 32];
    match std::env::var_os(SEED_ENV) {
        Some(value) if !value.is_empty() => {
            let parsed = value.to_str().map(|text| hex::decode_to_slice(text.trim(), &mut seed));
            if !matches!(parsed, Some(Ok(()))) {
                panic!("test-keys: {SEED_ENV} must be 64 hex digits");
            }
        }
        _ => {
            if let Err(e) = rand::TryRng::try_fill_bytes(&mut rand::rngs::SysRng, &mut seed) {
                panic!("test-keys: the OS random source failed: {e}");
            }
        }
    }
    seed
}

/// Shows the run seed with the first panic of each thread, then runs the hook that was there.
fn install_hook(seed: [u8; 32]) {
    if HOOK.get().is_some() || std::thread::panicking() {
        return;
    }
    HOOK.get_or_init(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if !SEED_SHOWN.try_with(|shown| shown.replace(true)).unwrap_or(false) {
                eprintln!("{SEED_ENV}={}", hex::encode(seed));
            }
            previous(info);
        }));
    });
}

/// SHA-256 in counter mode over the domain, the run seed, `kind`, each part and `N`; every
/// variable-length input is prefixed by its length.
fn derive<const N: usize>(kind: &[u8], parts: &[&[u8]]) -> [u8; N] {
    let seed = run_seed();
    let mut out = [0u8; N];
    for (block, chunk) in (0u64..).zip(out.chunks_mut(32)) {
        let mut hash = Sha256::new();
        hash.update(DOMAIN);
        hash.update(seed);
        absorb(&mut hash, kind);
        for part in parts {
            absorb(&mut hash, part);
        }
        hash.update(length(N).to_be_bytes());
        hash.update(block.to_be_bytes());
        for (byte, from) in chunk.iter_mut().zip(hash.finalize().iter()) {
            *byte = *from;
        }
    }
    out
}

fn absorb(hash: &mut Sha256, part: &[u8]) {
    hash.update(length(part.len()).to_be_bytes());
    hash.update(part);
}

fn length(n: usize) -> u64 {
    u64::try_from(n).unwrap_or(u64::MAX)
}

/// The first candidate `accept` takes: `bytes::<N>(label)`, then retries under the same label.
#[cfg(any(feature = "p256", feature = "p384", feature = "k256"))]
fn first_valid<const N: usize, K>(label: &[u8], mut accept: impl FnMut(&[u8; N]) -> Option<K>) -> K {
    for attempt in 0..MAX_ATTEMPTS {
        let candidate = if attempt == 0 {
            derive::<N>(LABELLED, &[label])
        } else {
            derive::<N>(RETRIED, &[label, &attempt.to_be_bytes()])
        };
        if let Some(key) = accept(&candidate) {
            return key;
        }
    }
    panic!("test-keys: no valid key for this label in {MAX_ATTEMPTS} attempts");
}

/// Ed25519 keys: the key of `label` has the seed [`seed32`](crate::seed32)`(label)`.
#[cfg(feature = "ed25519")]
pub mod ed25519 {
    /// The signing key whose seed is [`seed32`](crate::seed32)`(label)`.
    pub fn signing_key(label: impl AsRef<[u8]>) -> ed25519_dalek::SigningKey {
        ed25519_dalek::SigningKey::from_bytes(&crate::seed32(label))
    }
}

/// ML-DSA-65 keys: the key of `label` is generated from [`seed32`](crate::seed32)`(label)`.
#[cfg(feature = "mldsa65")]
pub mod mldsa65 {
    use fips204::traits::KeyGen as _;

    /// The key generation seed of `label`: [`seed32`](crate::seed32)`(label)`.
    pub fn seed(label: impl AsRef<[u8]>) -> [u8; 32] {
        crate::seed32(label)
    }

    /// The public and private key generated from [`seed`]`(label)`.
    pub fn keypair(label: impl AsRef<[u8]>) -> (fips204::ml_dsa_65::PublicKey, fips204::ml_dsa_65::PrivateKey) {
        fips204::ml_dsa_65::KG::keygen_from_seed(&seed(label))
    }
}

/// P-256 keys: the scalar of `label` is [`seed32`](crate::seed32)`(label)`, or a retry under
/// the same label in the rare case that it is not a valid scalar.
#[cfg(feature = "p256")]
pub mod p256 {
    use ::p256::ecdsa::SigningKey;
    use ::p256::pkcs8::EncodePublicKey as _;

    /// The signing key of `label`.
    pub fn signing_key(label: impl AsRef<[u8]>) -> SigningKey {
        crate::first_valid::<32, _>(label.as_ref(), |scalar| SigningKey::from_slice(scalar).ok())
    }

    /// The scalar of [`signing_key`]`(label)`.
    pub fn scalar(label: impl AsRef<[u8]>) -> [u8; 32] {
        signing_key(label).to_bytes().into()
    }

    /// The DER SubjectPublicKeyInfo of [`signing_key`]`(label)`.
    pub fn spki_der(label: impl AsRef<[u8]>) -> Vec<u8> {
        match signing_key(label).verifying_key().to_public_key_der() {
            Ok(der) => der.as_bytes().to_vec(),
            Err(e) => panic!("test-keys: a P-256 public key did not encode: {e}"),
        }
    }
}

/// P-384 keys: the scalar of `label` is [`bytes`](crate::bytes)`::<48>(label)`, or a retry
/// under the same label in the rare case that it is not a valid scalar.
#[cfg(feature = "p384")]
pub mod p384 {
    use ::p384::ecdsa::SigningKey;
    use ::p384::pkcs8::EncodePublicKey as _;

    /// The signing key of `label`.
    pub fn signing_key(label: impl AsRef<[u8]>) -> SigningKey {
        crate::first_valid::<48, _>(label.as_ref(), |scalar| SigningKey::from_slice(scalar).ok())
    }

    /// The scalar of [`signing_key`]`(label)`.
    pub fn scalar(label: impl AsRef<[u8]>) -> [u8; 48] {
        signing_key(label).to_bytes().into()
    }

    /// The DER SubjectPublicKeyInfo of [`signing_key`]`(label)`.
    pub fn spki_der(label: impl AsRef<[u8]>) -> Vec<u8> {
        match signing_key(label).verifying_key().to_public_key_der() {
            Ok(der) => der.as_bytes().to_vec(),
            Err(e) => panic!("test-keys: a P-384 public key did not encode: {e}"),
        }
    }
}

/// secp256k1 keys: the scalar of `label` is [`seed32`](crate::seed32)`(label)`, or a retry
/// under the same label in the rare case that it is not a valid scalar.
#[cfg(feature = "k256")]
pub mod k256 {
    use ::k256::ecdsa::SigningKey;
    use ::k256::pkcs8::EncodePublicKey as _;

    /// The signing key of `label`.
    pub fn signing_key(label: impl AsRef<[u8]>) -> SigningKey {
        crate::first_valid::<32, _>(label.as_ref(), |scalar| SigningKey::from_slice(scalar).ok())
    }

    /// The scalar of [`signing_key`]`(label)`.
    pub fn scalar(label: impl AsRef<[u8]>) -> [u8; 32] {
        signing_key(label).to_bytes().into()
    }

    /// The DER SubjectPublicKeyInfo of [`signing_key`]`(label)`.
    pub fn spki_der(label: impl AsRef<[u8]>) -> Vec<u8> {
        match signing_key(label).verifying_key().to_public_key_der() {
            Ok(der) => der.as_bytes().to_vec(),
            Err(e) => panic!("test-keys: a secp256k1 public key did not encode: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    use ::p256::pkcs8::DecodePublicKey as _;
    use fips204::traits::SerDes as _;

    /// Set in a child to make [`probe`] print its key's hash and a dummy, or panic.
    const PROBE_ENV: &str = "TEST_KEYS_PROBE";

    fn sha256_hex(bytes: &[u8]) -> String {
        hex::encode(Sha256::digest(bytes))
    }

    /// Runs [`probe`] in a new process of this test binary: whether it passed, and its output.
    fn run_probe(mode: &str, env: Option<(&str, String)>) -> (bool, String) {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", "tests::probe", "--nocapture", "--test-threads=1"])
            .env(PROBE_ENV, mode)
            .env_remove(SEED_ENV)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some((name, value)) = env {
            command.env(name, value);
        }
        let mut child = command.spawn().unwrap();
        // Both pipes are read while the child runs, so a full one never holds it up.
        let (stdout, stderr) = (read_all(child.stdout.take().unwrap()), read_all(child.stderr.take().unwrap()));
        let deadline = Instant::now() + Duration::from_secs(120);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("the probe process did not finish");
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        (status.success(), stdout.join().unwrap() + &stderr.join().unwrap())
    }

    /// Reads a child's pipe to its end, on a thread of its own.
    fn read_all(mut pipe: impl std::io::Read + Send + 'static) -> std::thread::JoinHandle<String> {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            pipe.read_to_end(&mut bytes).unwrap();
            String::from_utf8_lossy(&bytes).into_owned()
        })
    }

    /// The value printed after `name` in `text`, up to the end of its word.
    fn printed(text: &str, name: &str) -> Option<String> {
        text.lines()
            .find_map(|line| line.split_once(name))
            .and_then(|(_, rest)| rest.split_whitespace().next())
            .map(str::to_string)
    }

    #[test]
    fn probe() {
        match std::env::var(PROBE_ENV).as_deref() {
            Ok("print") => {
                println!("\nprobe-key-sha256={}", sha256_hex(&seed32("probe")));
                println!("probe-dummy={}", hex::encode(dummy::<40>("probe")));
            }
            Ok("panic") => {
                let _ = seed32("probe");
                panic!("the probe panics");
            }
            _ => {}
        }
    }

    #[test]
    fn a_label_gives_the_same_bytes_within_a_run_and_another_label_others() {
        assert_eq!(seed32("a"), seed32("a"));
        assert_ne!(seed32("a"), seed32("b"));
        assert_eq!(seed32("a"), bytes::<32>("a"));
        assert_eq!(seed32(String::from("a")), seed32(b"a"));
        assert_eq!(bytes::<48>("a"), bytes::<48>("a"));
        assert_ne!(bytes::<48>("a")[..32], bytes::<32>("a"), "the length is part of the input");
        assert_ne!(bytes::<64>("a")[..32], bytes::<64>("a")[32..], "each block differs");
        assert_ne!(seed32("a"), run_seed());
        assert_eq!(bytes::<0>("a"), [0u8; 0]);
    }

    #[test]
    fn fresh_bytes_differ_on_every_call() {
        let first = fresh::<32>();
        let second = fresh::<32>();
        assert_ne!(first, second);
        assert_ne!(first, seed32("a"));
        assert_ne!(fresh::<48>()[..32], fresh::<48>()[..32]);
    }

    #[test]
    fn a_dummy_is_its_tag_repeated_and_the_same_in_another_process() {
        assert_eq!(&dummy::<20>("ab"), b"dummy:ab/dummy:ab/du");
        assert_eq!(&dummy::<7>(""), b"dummy:/");
        assert_eq!(&dummy::<9>("ab"), b"dummy:ab/");
        let (passed, text) = run_probe("print", None);
        assert!(passed, "the probe passes");
        assert_eq!(printed(&text, "probe-dummy="), Some(hex::encode(dummy::<40>("probe"))));
    }

    #[test]
    #[should_panic(expected = "the dummy tag \"abc\" does not fit in 9 bytes")]
    fn a_dummy_refuses_a_tag_that_would_be_cut() {
        dummy::<9>("abc");
    }

    #[test]
    fn two_processes_make_different_keys() {
        let (passed_a, a) = run_probe("print", None);
        let (passed_b, b) = run_probe("print", None);
        assert!(passed_a && passed_b, "the probes pass");
        let a = printed(&a, "probe-key-sha256=").unwrap();
        let b = printed(&b, "probe-key-sha256=").unwrap();
        assert_ne!(a, b, "two runs, two keys");
        assert_ne!(a, sha256_hex(&seed32("probe")), "and neither is this run's key");
    }

    #[test]
    fn the_seed_variable_makes_the_same_keys_in_two_processes() {
        let ours = Some(sha256_hex(&seed32("probe")));
        let (passed_a, a) = run_probe("print", Some(child_env()));
        let (passed_b, b) = run_probe("print", Some(child_env()));
        assert!(passed_a && passed_b, "the probes pass");
        assert!(printed(&a, "probe-key-sha256=") == ours, "the first child makes this run's key");
        assert!(printed(&b, "probe-key-sha256=") == ours, "the second child makes it too");
    }

    #[test]
    fn a_panic_shows_the_seed_once() {
        let (name, value) = child_env();
        let (passed, text) = run_probe("panic", Some((name, value.clone())));
        assert!(!passed, "the probe fails");
        assert!(text.contains(&format!("{name}={value}")), "the seed is shown");
        assert_eq!(text.matches(&format!("{name}=")).count(), 1, "once");
    }

    #[test]
    fn a_malformed_seed_variable_stops_with_a_clear_message() {
        let (passed, text) = run_probe("print", Some((SEED_ENV, "not hex".to_string())));
        assert!(!passed, "the probe fails");
        assert!(text.contains("TEST_KEY_SEED must be 64 hex digits"), "{text}");
        assert_eq!(printed(&text, "probe-key-sha256="), None);
    }

    #[test]
    fn a_rejected_candidate_is_retried_under_the_same_label() {
        let mut seen = Vec::new();
        let taken = first_valid::<32, _>(b"r", |candidate| {
            seen.push(*candidate);
            (seen.len() == 3).then_some(*candidate)
        });
        assert_eq!(seen.len(), 3);
        assert_eq!(seen[0], seed32("r"));
        assert_eq!(taken, seen[2]);
        assert!(seen[0] != seen[1] && seen[1] != seen[2] && seen[0] != seen[2]);
        let mut again = Vec::new();
        first_valid::<32, _>(b"r", |candidate| {
            again.push(*candidate);
            (again.len() == 3).then_some(())
        });
        assert_eq!(seen, again, "the retries are the same within a run");
    }

    #[test]
    #[should_panic(expected = "no valid key for this label")]
    fn a_label_without_a_valid_candidate_stops() {
        first_valid::<32, ()>(b"never", |_| None);
    }

    #[test]
    fn ed25519_and_ml_dsa_keys_follow_their_labels() {
        assert_eq!(crate::ed25519::signing_key("e").to_bytes(), seed32("e"));
        assert_ne!(crate::ed25519::signing_key("e").verifying_key(), crate::ed25519::signing_key("f").verifying_key());
        assert_eq!(crate::mldsa65::seed("m"), seed32("m"));
        let public = crate::mldsa65::keypair("m").0.into_bytes();
        assert_eq!(public, crate::mldsa65::keypair("m").0.into_bytes());
        assert_ne!(public, crate::mldsa65::keypair("n").0.into_bytes());
    }

    #[test]
    fn p256_keys_follow_their_labels() {
        let key = crate::p256::signing_key("p");
        assert_eq!(key.to_bytes(), crate::p256::signing_key("p").to_bytes());
        assert_eq!(crate::p256::scalar("p"), <[u8; 32]>::from(key.to_bytes()));
        let first = seed32("p");
        assert!(crate::p256::scalar("p") == first || ::p256::ecdsa::SigningKey::from_slice(&first).is_err());
        assert_ne!(crate::p256::scalar("p"), crate::p256::scalar("q"));
        let parsed = ::p256::ecdsa::VerifyingKey::from_public_key_der(&crate::p256::spki_der("p")).unwrap();
        assert_eq!(&parsed, key.verifying_key());
    }

    #[test]
    fn p384_keys_follow_their_labels() {
        let key = crate::p384::signing_key("p");
        assert_eq!(key.to_bytes(), crate::p384::signing_key("p").to_bytes());
        assert_eq!(crate::p384::scalar("p"), <[u8; 48]>::from(key.to_bytes()));
        let first = bytes::<48>("p");
        assert!(crate::p384::scalar("p") == first || ::p384::ecdsa::SigningKey::from_slice(&first).is_err());
        assert_ne!(crate::p384::scalar("p"), crate::p384::scalar("q"));
        let parsed = ::p384::ecdsa::VerifyingKey::from_public_key_der(&crate::p384::spki_der("p")).unwrap();
        assert_eq!(&parsed, key.verifying_key());
    }

    #[test]
    fn k256_keys_follow_their_labels() {
        let key = crate::k256::signing_key("k");
        assert_eq!(key.to_bytes(), crate::k256::signing_key("k").to_bytes());
        assert_eq!(crate::k256::scalar("k"), <[u8; 32]>::from(key.to_bytes()));
        let first = seed32("k");
        assert!(crate::k256::scalar("k") == first || ::k256::ecdsa::SigningKey::from_slice(&first).is_err());
        assert_ne!(crate::k256::scalar("k"), crate::k256::scalar("q"));
        let parsed = ::k256::ecdsa::VerifyingKey::from_public_key_der(&crate::k256::spki_der("k")).unwrap();
        assert_eq!(&parsed, key.verifying_key());
    }
}
