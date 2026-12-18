//! Key files: one JSON file per key reference, readable by its owner only.

use std::fs;
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::Path;

use anyhow::{Context, Result, anyhow, bail, ensure};
use rand::TryRng as _;
use serde::{Deserialize, Serialize};
use signing_gate::local::{LocalKey, LocalKeys};
use zeroize::{Zeroize, Zeroizing};

const MAX_KEY_FILE_BYTES: u64 = 4096;
const MAX_KEY_FILES: usize = 64;
const KEYGEN_ATTEMPTS: usize = 8;

/// What a key file holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum KeyKind {
    /// An operational P-384 key: its 48-byte scalar.
    P384,
    /// An operational ML-DSA-65 key: its 32-byte seed.
    Mldsa65,
    /// A quote key: its 32-byte secp256k1 scalar.
    Secp256k1,
}

impl KeyKind {
    fn secret_len(self) -> usize {
        match self {
            Self::P384 => 48,
            Self::Mldsa65 | Self::Secp256k1 => 32,
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct KeyFile {
    kind: KeyKind,
    secret_hex: String,
}

impl Drop for KeyFile {
    fn drop(&mut self) {
        self.secret_hex.zeroize();
    }
}

/// A key reference is a plain file name.
pub fn valid_key_ref(key_ref: &str) -> bool {
    (1..=64).contains(&key_ref.len())
        && !key_ref.starts_with('.')
        && key_ref.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn private(mode: u32) -> bool {
    mode & 0o077 == 0
}

fn local_key(kind: KeyKind, secret: &[u8]) -> Result<LocalKey> {
    ensure!(secret.len() == kind.secret_len(), "a {kind:?} secret is {} bytes", kind.secret_len());
    match kind {
        KeyKind::P384 => LocalKey::p384(secret),
        KeyKind::Secp256k1 => LocalKey::quote(secret),
        KeyKind::Mldsa65 => {
            let mut seed = Zeroizing::new([0u8; 32]);
            for (to, from) in seed.iter_mut().zip(secret) {
                *to = *from;
            }
            Ok(LocalKey::mldsa65(&seed))
        }
    }
}

/// Every key in `dir`, by file name. The folder and its files must be private.
pub fn load(dir: &Path) -> Result<LocalKeys> {
    let meta = fs::metadata(dir).with_context(|| format!("key folder {}", dir.display()))?;
    ensure!(meta.is_dir(), "{} is not a folder", dir.display());
    ensure!(private(meta.permissions().mode()), "key folder {} is open to group or others", dir.display());
    let mut keys = LocalKeys::default();
    let mut count = 0usize;
    for entry in fs::read_dir(dir).with_context(|| format!("key folder {}", dir.display()))? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(key_ref) = name.to_str().filter(|n| valid_key_ref(n)) else {
            continue;
        };
        let meta = fs::symlink_metadata(entry.path())?;
        if !meta.is_file() {
            continue;
        }
        count = count.checked_add(1).ok_or_else(|| anyhow!("too many key files"))?;
        ensure!(count <= MAX_KEY_FILES, "more than {MAX_KEY_FILES} key files in {}", dir.display());
        ensure!(private(meta.permissions().mode()), "key file {key_ref} is open to group or others");
        ensure!(meta.len() <= MAX_KEY_FILE_BYTES, "key file {key_ref} is too large");
        let bytes = Zeroizing::new(fs::read(entry.path()).with_context(|| format!("key file {key_ref}"))?);
        let file: KeyFile = serde_json::from_slice(&bytes).map_err(|_| anyhow!("key file {key_ref} is not a key"))?;
        let secret = Zeroizing::new(hex::decode(&file.secret_hex).map_err(|_| anyhow!("key file {key_ref} is not hex"))?);
        let key = local_key(file.kind, &secret).with_context(|| format!("key file {key_ref}"))?;
        keys.insert(key_ref, key);
    }
    Ok(keys)
}

/// Writes a new key to `dir/key_ref`; returns its SPKI in hex. Never overwrites.
pub fn generate(dir: &Path, key_ref: &str, kind: KeyKind) -> Result<String> {
    ensure!(valid_key_ref(key_ref), "`{key_ref}` is not a key reference (letters, digits, . _ -)");
    fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    let meta = fs::metadata(dir)?;
    ensure!(private(meta.permissions().mode()), "key folder {} is open to group or others", dir.display());
    let mut secret = Zeroizing::new(vec![0u8; kind.secret_len()]);
    let mut made = None;
    for _ in 0..KEYGEN_ATTEMPTS {
        rand::rngs::SysRng
            .try_fill_bytes(&mut secret)
            .map_err(|e| anyhow!("OS random source failed: {e}"))?;
        if let Ok(key) = local_key(kind, &secret) {
            made = Some(key);
            break;
        }
    }
    let Some(key) = made else {
        bail!("no valid {kind:?} key in {KEYGEN_ATTEMPTS} attempts");
    };
    let spki = key.spki_hex()?;
    let file = KeyFile {
        kind,
        secret_hex: hex::encode(&*secret),
    };
    let text = Zeroizing::new(serde_json::to_vec(&file)?);
    let path = dir.join(key_ref);
    let mut out = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .with_context(|| format!("key file {}", path.display()))?;
    out.write_all(&text)?;
    out.sync_all()?;
    Ok(spki)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("los-keys-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn generated_keys_load_and_sign() {
        let dir = folder("roundtrip");
        let p384 = generate(&dir, "op-p384", KeyKind::P384).unwrap();
        let mldsa = generate(&dir, "op-mldsa65", KeyKind::Mldsa65).unwrap();
        let quote = generate(&dir, "quote", KeyKind::Secp256k1).unwrap();
        assert!(generate(&dir, "quote", KeyKind::Secp256k1).is_err(), "never overwrites");
        let keys = load(&dir).unwrap();
        assert_eq!(keys.get("op-p384").unwrap().spki_hex().unwrap(), p384);
        assert_eq!(keys.get("op-mldsa65").unwrap().spki_hex().unwrap(), mldsa);
        assert_eq!(keys.get("quote").unwrap().spki_hex().unwrap(), quote);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn open_files_and_folders_are_refused() {
        let dir = folder("open");
        generate(&dir, "op-p384", KeyKind::P384).unwrap();
        fs::set_permissions(dir.join("op-p384"), fs::Permissions::from_mode(0o640)).unwrap();
        assert!(load(&dir).err().unwrap().to_string().contains("open to group"));
        fs::set_permissions(dir.join("op-p384"), fs::Permissions::from_mode(0o600)).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o750)).unwrap();
        assert!(load(&dir).err().unwrap().to_string().contains("open to group"));
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(load(&dir).is_ok());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn key_references_are_plain_names() {
        assert!(valid_key_ref("op-p384.v2_1"));
        for bad in ["", ".hidden", "a/b", "../x", "a b", &"x".repeat(65)] {
            assert!(!valid_key_ref(bad), "{bad}");
        }
        assert!(generate(&folder("names"), "../escape", KeyKind::P384).is_err());
    }
}
