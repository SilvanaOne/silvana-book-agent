//! An offline root pair kept as an 88-byte seed record:
//! `"SR01" ‖ P-384 scalar ‖ ML-DSA-65 seed ‖ the first 4 bytes of SHA-256 over the rest`.

use std::borrow::Cow;

use anyhow::{Result, anyhow, bail, ensure};
use message_signing::{ML_DSA_65_SPKI_LEN, P384_SPKI_LEN, PartyPublicKey};
use rand::TryRng as _;
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::secret::{SealedPartyKey, Secret};

pub const SEED_RECORD_LEN: usize = 88;
const MAGIC: &[u8; 4] = b"SR01";
const BODY_LEN: usize = 84;
/// Bytes per line of the paper sheet; 11 lines hold the record.
pub const SHEET_LINE_BYTES: usize = 8;
pub const SHEET_LINES: usize = 11;

/// A root pair opened from its seed record; the private halves stay sealed.
pub struct RootSeed {
    p384: Secret<48>,
    mldsa65: SealedPartyKey,
    p384_spki: [u8; P384_SPKI_LEN],
    mldsa65_spki: [u8; ML_DSA_65_SPKI_LEN],
}

impl std::fmt::Debug for RootSeed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RootSeed(..)")
    }
}

fn copy_into(dst: &mut [u8], src: impl IntoIterator<Item = u8>) {
    for (d, s) in dst.iter_mut().zip(src) {
        *d = s;
    }
}

fn checksum(record: &[u8; SEED_RECORD_LEN]) -> Result<[u8; 4]> {
    let body = record.get(..BODY_LEN).ok_or_else(|| anyhow!("seed record too short"))?;
    let digest = Sha256::digest(body);
    let (sum, _) = digest
        .split_first_chunk::<4>()
        .ok_or_else(|| anyhow!("short digest"))?;
    Ok(*sum)
}

/// The scalar and the ML-DSA-65 seed of a record whose magic and checksum hold.
fn parts(record: &[u8; SEED_RECORD_LEN]) -> Result<(&[u8; 48], &[u8; 32])> {
    let (magic, rest) = record
        .split_first_chunk::<4>()
        .ok_or_else(|| anyhow!("seed record too short"))?;
    ensure!(magic == MAGIC, "not a root seed record");
    let (scalar, rest) = rest
        .split_first_chunk::<48>()
        .ok_or_else(|| anyhow!("seed record too short"))?;
    let (seed, sum) = rest
        .split_first_chunk::<32>()
        .ok_or_else(|| anyhow!("seed record too short"))?;
    ensure!(sum == checksum(record)?.as_slice(), "the seed record's checksum does not match");
    Ok((scalar, seed))
}

/// A record from its two secrets.
pub fn assemble(scalar: &[u8; 48], seed: &[u8; 32]) -> Result<Zeroizing<[u8; SEED_RECORD_LEN]>> {
    let mut record = Zeroizing::new([0u8; SEED_RECORD_LEN]);
    copy_into(
        record.as_mut_slice(),
        MAGIC.iter().chain(scalar.iter()).chain(seed.iter()).copied(),
    );
    let sum = checksum(&record)?;
    let tail = record
        .get_mut(BODY_LEN..)
        .ok_or_else(|| anyhow!("seed record too short"))?;
    copy_into(tail, sum);
    Ok(record)
}

/// A fresh record from the OS random source.
pub fn generate_record() -> Result<Zeroizing<[u8; SEED_RECORD_LEN]>> {
    let mut seed = Zeroizing::new([0u8; 32]);
    let mut scalar = Zeroizing::new([0u8; 48]);
    for _ in 0..8 {
        rand::rngs::SysRng
            .try_fill_bytes(scalar.as_mut_slice())
            .map_err(|e| anyhow!("OS RNG failed generating a root key: {e}"))?;
        if p384::SecretKey::from_slice(scalar.as_slice()).is_ok() {
            rand::rngs::SysRng
                .try_fill_bytes(seed.as_mut_slice())
                .map_err(|e| anyhow!("OS RNG failed generating a root key: {e}"))?;
            return assemble(&scalar, &seed);
        }
    }
    bail!("no valid P-384 scalar drawn")
}

/// A record written as hex; whitespace is ignored.
pub fn record_from_hex(text: &str) -> Result<Zeroizing<[u8; SEED_RECORD_LEN]>> {
    let mut digits = Zeroizing::new(String::with_capacity(text.len()));
    digits.extend(text.chars().filter(|c| !c.is_ascii_whitespace()));
    let mut record = Zeroizing::new([0u8; SEED_RECORD_LEN]);
    hex::decode_to_slice(digits.as_str(), record.as_mut_slice())
        .map_err(|_| anyhow!("a seed record is {} hex digits", SEED_RECORD_LEN.saturating_mul(2)))?;
    parts(&record)?;
    Ok(record)
}

/// A record as one line of lowercase hex, in a buffer with room left for a newline.
pub fn record_to_hex(record: &[u8; SEED_RECORD_LEN]) -> Zeroizing<String> {
    let mut text = Zeroizing::new(String::with_capacity(RECORD_HEX_CAPACITY));
    push_hex(&mut text, record);
    text
}

/// The record's 176 hex digits and a newline.
const RECORD_HEX_CAPACITY: usize = 177;
/// A sheet line: its number, 4 groups of 2 bytes and the check byte, apart by 2, 1 and 2 spaces.
const SHEET_LINE_CHARS: usize = 27;

/// Appends `bytes` as lowercase hex to `out`, sized by the caller so that it never grows.
fn push_hex(out: &mut String, bytes: &[u8]) {
    for byte in bytes {
        let mut pair = Zeroizing::new([0u8; 2]);
        if hex::encode_to_slice([*byte], pair.as_mut_slice()).is_ok() {
            pair.iter().for_each(|digit| out.push(char::from(*digit)));
        }
    }
}

fn line_check(line: u8, bytes: &[u8]) -> u8 {
    let mut hasher = Sha256::new();
    hasher.update([line]);
    hasher.update(bytes);
    hasher.finalize().first().copied().unwrap_or_default()
}

/// The paper sheet: numbered lines of 8 bytes, each with a check byte that names a mistyped line.
pub fn sheet_lines(record: &[u8; SEED_RECORD_LEN]) -> Vec<Zeroizing<String>> {
    record
        .chunks(SHEET_LINE_BYTES)
        .zip(1u8..)
        .map(|(bytes, n)| {
            let mut line = Zeroizing::new(String::with_capacity(SHEET_LINE_CHARS));
            line.push_str(&format!("{n:02}"));
            for (i, group) in bytes.chunks(2).enumerate() {
                line.push_str(if i == 0 { "  " } else { " " });
                push_hex(&mut line, group);
            }
            line.push_str("  ");
            push_hex(&mut line, &[line_check(n, bytes)]);
            line
        })
        .collect()
}

/// One sheet line typed back: its number and bytes once its check byte holds; `None` if blank.
pub fn sheet_line(raw: &str) -> Result<Option<(u8, Zeroizing<[u8; SHEET_LINE_BYTES]>)>> {
    let tokens: Vec<&str> = raw.split_whitespace().collect();
    let Some((first, rest)) = tokens.split_first() else {
        return Ok(None);
    };
    let n: u8 = first.parse().map_err(|_| anyhow!("a sheet line starts with its number"))?;
    let Some((check, groups)) = rest.split_last() else {
        bail!("line {n} is incomplete");
    };
    ensure!((1..=SHEET_LINES).contains(&usize::from(n)), "line {n} is not a sheet line");
    let digits = Zeroizing::new(groups.concat());
    let mut bytes = Zeroizing::new([0u8; SHEET_LINE_BYTES]);
    hex::decode_to_slice(digits.as_str(), bytes.as_mut_slice())
        .map_err(|_| anyhow!("line {n} does not hold {SHEET_LINE_BYTES} bytes of hex"))?;
    let check = u8::from_str_radix(check, 16).map_err(|_| anyhow!("line {n}'s check is not hex"))?;
    ensure!(check == line_check(n, bytes.as_slice()), "line {n} is mistyped");
    Ok(Some((n, bytes)))
}

/// A record typed back from its sheet, line by line.
pub fn record_from_sheet(text: &str) -> Result<Zeroizing<[u8; SEED_RECORD_LEN]>> {
    let mut sheet = SheetRecord::default();
    for raw in text.lines() {
        if let Some((n, bytes)) = sheet_line(raw)? {
            sheet.put(n, &bytes)?;
        }
    }
    sheet.finish()
}

/// A record gathered from its sheet lines, each given once, without a copy of the typed text.
pub struct SheetRecord {
    record: Zeroizing<[u8; SEED_RECORD_LEN]>,
    seen: [bool; SHEET_LINES],
}

impl Default for SheetRecord {
    fn default() -> Self {
        Self { record: Zeroizing::new([0u8; SEED_RECORD_LEN]), seen: [false; SHEET_LINES] }
    }
}

impl SheetRecord {
    /// Places line `n`; a line given twice is refused.
    pub fn put(&mut self, n: u8, bytes: &[u8; SHEET_LINE_BYTES]) -> Result<()> {
        let index = usize::from(n)
            .checked_sub(1)
            .ok_or_else(|| anyhow!("line {n} is not a sheet line"))?;
        let slot = self.seen.get_mut(index).ok_or_else(|| anyhow!("line {n} is not a sheet line"))?;
        ensure!(!*slot, "line {n} appears twice");
        *slot = true;
        let offset = index.saturating_mul(SHEET_LINE_BYTES);
        let dst = self
            .record
            .get_mut(offset..)
            .ok_or_else(|| anyhow!("line {n} is not a sheet line"))?;
        copy_into(dst, bytes.iter().copied());
        Ok(())
    }

    /// The record once every line is in and its magic and checksum hold.
    pub fn finish(self) -> Result<Zeroizing<[u8; SEED_RECORD_LEN]>> {
        if let Some(missing) = self.seen.iter().position(|s| !s) {
            bail!("line {} is missing", missing.saturating_add(1));
        }
        parts(&self.record)?;
        Ok(self.record)
    }
}

impl RootSeed {
    /// Opens a record: its magic, checksum and scalar must hold.
    pub fn open(record: &[u8; SEED_RECORD_LEN]) -> Result<Self> {
        let (scalar, seed) = parts(record)?;
        let mut scalar = Zeroizing::new(*scalar);
        let mut seed = Zeroizing::new(*seed);
        let p384 = Secret::seal(&mut scalar).map_err(|e| anyhow!("{e}"))?;
        let mldsa65 = SealedPartyKey::seal_ml_dsa_65_seed(&mut seed).map_err(|e| anyhow!("{e}"))?;
        let (p384_spki, _) = super::sign_p384_secret(&p384, None)?;
        let (mldsa65_spki, _) = super::sign_mldsa65_sealed(&mldsa65, None)?;
        Ok(Self {
            p384,
            mldsa65,
            p384_spki,
            mldsa65_spki,
        })
    }

    pub fn p384_spki(&self) -> &[u8; P384_SPKI_LEN] {
        &self.p384_spki
    }

    pub fn mldsa65_spki(&self) -> &[u8; ML_DSA_65_SPKI_LEN] {
        &self.mldsa65_spki
    }

    /// The P-384 and ML-DSA-65 public keys.
    pub fn public_keys(&self) -> [PartyPublicKey; 2] {
        [
            PartyPublicKey::EcP384(self.p384_spki),
            PartyPublicKey::MlDsa65(self.mldsa65_spki),
        ]
    }

    /// The namespace the pair owns together, as a party's decentralized namespace.
    pub fn namespace(&self) -> Result<String> {
        let [p384, mldsa65] = self.public_keys();
        message_signing::compute_decentralized_namespace(&[&p384.canton_fingerprint(), &mldsa65.canton_fingerprint()])
    }

    /// Both signatures over `message`: P-384 DER and ML-DSA-65 with an empty context.
    pub fn sign(&self, message: &[u8]) -> Result<(Vec<u8>, Vec<u8>)> {
        let (p384_spki, p384) = super::sign_p384_secret(&self.p384, Some(Cow::Borrowed(message)))?;
        let (mldsa65_spki, mldsa65) = super::sign_mldsa65_sealed(&self.mldsa65, Some(Cow::Borrowed(message)))?;
        ensure!(
            p384_spki == self.p384_spki && mldsa65_spki == self.mldsa65_spki,
            "the root keys changed while signing"
        );
        Ok((
            p384.ok_or_else(|| anyhow!("missing root P-384 signature"))?,
            mldsa65.ok_or_else(|| anyhow!("missing root ML-DSA-65 signature"))?,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const P384_LABEL: &str = "agent_logic.root_seed.p384";
    const MLDSA65_LABEL: &str = "agent_logic.root_seed.mldsa65";

    fn fixed() -> Zeroizing<[u8; SEED_RECORD_LEN]> {
        assemble(&test_keys::p384::scalar(P384_LABEL), &test_keys::mldsa65::seed(MLDSA65_LABEL)).unwrap()
    }

    #[test]
    fn a_record_opens_to_the_keys_of_its_secrets() {
        let record = fixed();
        assert_eq!(record.get(..4), Some(MAGIC.as_slice()));
        let root = RootSeed::open(&record).unwrap();
        let p384 = test_keys::p384::signing_key(P384_LABEL);
        let spki = p384::pkcs8::EncodePublicKey::to_public_key_der(p384.verifying_key()).unwrap();
        assert_eq!(root.p384_spki().as_slice(), spki.as_bytes());
        let (pk, _) = <fips204::ml_dsa_65::KG as fips204::traits::KeyGen>::keygen_from_seed(&test_keys::mldsa65::seed(MLDSA65_LABEL));
        let mldsa65 = PartyPublicKey::from_ml_dsa_65_raw(&fips204::traits::SerDes::into_bytes(pk)).unwrap();
        assert_eq!(root.public_keys()[1], mldsa65);
        assert!(root.namespace().unwrap().starts_with("1220"));
    }

    #[test]
    fn generated_records_differ_and_round_trip_through_hex_and_the_sheet() {
        let a = generate_record().unwrap();
        let b = generate_record().unwrap();
        assert_ne!(a.as_slice(), b.as_slice());
        assert_eq!(record_from_hex(&record_to_hex(&a)).unwrap().as_slice(), a.as_slice());
        let sheet: Vec<String> = sheet_lines(&a).iter().map(|l| l.to_string()).collect();
        assert_eq!(sheet.len(), SHEET_LINES);
        let mut shuffled = sheet.clone();
        shuffled.reverse();
        assert_eq!(record_from_sheet(&shuffled.join("\n")).unwrap().as_slice(), a.as_slice());
        RootSeed::open(&a).unwrap();
    }

    #[test]
    fn the_sheet_and_the_hex_keep_their_format_and_lines_are_placed_once() {
        let record = fixed();
        let lines = sheet_lines(&record);
        for (line, (bytes, n)) in lines.iter().zip(record.chunks(SHEET_LINE_BYTES).zip(1u8..)) {
            let groups: Vec<String> = bytes.chunks(2).map(hex::encode).collect();
            let before = format!("{n:02}  {}  {:02x}", groups.join(" "), line_check(n, bytes));
            assert_eq!(line.as_str(), before);
            assert_eq!(line.len(), SHEET_LINE_CHARS);
        }
        let text = record_to_hex(&record);
        assert_eq!(text.as_str(), hex::encode(record.as_slice()));
        assert!(text.capacity() >= RECORD_HEX_CAPACITY && text.len() < RECORD_HEX_CAPACITY);

        let mut sheet = SheetRecord::default();
        let line = [0u8; SHEET_LINE_BYTES];
        assert!(sheet.put(0, &line).unwrap_err().to_string().contains("line 0"));
        assert!(sheet.put(12, &line).unwrap_err().to_string().contains("line 12"));
        sheet.put(3, &line).unwrap();
        assert!(sheet.put(3, &line).unwrap_err().to_string().contains("twice"));
        assert!(sheet.finish().unwrap_err().to_string().contains("line 1 is missing"));
    }

    #[test]
    fn damaged_records_and_sheets_are_refused() {
        let record = fixed();
        let mut flipped = *record;
        flipped[40] ^= 1;
        assert!(RootSeed::open(&flipped).is_err());
        let mut magic = *record;
        magic[3] = b'2';
        assert!(RootSeed::open(&magic).is_err());
        assert!(record_from_hex("00").is_err());
        let zero = assemble(&[0u8; 48], &test_keys::mldsa65::seed("agent_logic.root_seed.zero_scalar")).unwrap();
        assert!(RootSeed::open(&zero).is_err());

        let sheet: Vec<String> = sheet_lines(&record).iter().map(|l| l.to_string()).collect();
        let mut typo = sheet.clone();
        // One changed digit in 256 keeps the line's one-byte check, so the test takes one that breaks it.
        typo[4] = "0123456789abcdef"
            .chars()
            .map(|digit| format!("{}{digit}{}", &sheet[4][..4], &sheet[4][5..]))
            .find(|line| sheet_line(line).is_err())
            .unwrap();
        let err = record_from_sheet(&typo.join("\n")).unwrap_err().to_string();
        assert!(err.contains("line 5"), "{err}");
        let short = sheet[..10].join("\n");
        assert!(record_from_sheet(&short).unwrap_err().to_string().contains("line 11"));
        let twice = format!("{}\n{}", sheet.join("\n"), sheet[0]);
        assert!(record_from_sheet(&twice).unwrap_err().to_string().contains("twice"));
    }

    #[test]
    fn signatures_verify_under_the_pair() {
        let root = RootSeed::open(&fixed()).unwrap();
        let message = b"a topology hash or a digest";
        let (p384, mldsa65) = root.sign(message).unwrap();
        let [p384_key, mldsa65_key] = root.public_keys();
        signing_gate::bytes::verify_p384(&p384_key, message, &p384).unwrap();
        signing_gate::bytes::verify_mldsa65(&mldsa65_key, message, &mldsa65).unwrap();
        assert!(signing_gate::bytes::verify_p384(&p384_key, b"other", &p384).is_err());
    }
}
