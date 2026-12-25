//! Fixed-size secrets kept AES-256-GCM encrypted in memory. Plaintext is
//! reachable only through a short-lived [`Exposed`] guard that zeroes on drop.

use std::fmt;
use std::ops::Deref;
use std::sync::Arc;

use aes_gcm::aead::Aead;
use aes_gcm::{Aes256Gcm, KeyInit, Nonce};
use rand::TryRng;
use zeroize::Zeroize;

pub use zeroize::Zeroizing;

const NONCE_LEN: usize = 12;

/// Why a secret could not be sealed or opened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SecretError {
    /// The OS random source failed while sealing.
    Rng,
    /// Encryption failed while sealing.
    Seal,
    /// The sealed buffer does not open to `N` bytes.
    Corrupt,
    /// The key is held by the operational signer.
    Remote,
}

impl fmt::Display for SecretError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Rng => "random source failed while sealing a secret",
            Self::Seal => "could not seal a secret",
            Self::Corrupt => "sealed secret is corrupt",
            Self::Remote => "the key is held by the operational signer",
        })
    }
}

impl std::error::Error for SecretError {}

/// Sealed key material. Clones are cheap and share the same sealed buffer.
#[derive(Clone)]
pub struct Secret<const N: usize> {
    inner: Arc<Sealed>,
}

/// Per-secret cipher key plus `nonce || ciphertext || tag`.
struct Sealed {
    key: Box<[u8; 32]>,
    payload: Vec<u8>,
}

impl Drop for Sealed {
    fn drop(&mut self) {
        self.key.zeroize();
        self.payload.zeroize();
    }
}

impl<const N: usize> Secret<N> {
    /// Seal `bytes`; the input buffer is zeroed before returning, also on error.
    pub fn seal(bytes: &mut [u8; N]) -> Result<Self, SecretError> {
        let sealed = seal_with(bytes, &mut rand::rngs::SysRng);
        bytes.zeroize();
        sealed.map(|s| Self { inner: Arc::new(s) })
    }

    /// Decrypt into a guard; the plaintext copy is zeroed when the guard drops.
    pub fn expose(&self) -> Result<Exposed<N>, SecretError> {
        let cipher = Aes256Gcm::new((&*self.inner.key).into());
        let (nonce, ct) = self
            .inner
            .payload
            .split_first_chunk::<NONCE_LEN>()
            .ok_or(SecretError::Corrupt)?;
        let plaintext = Zeroizing::new(
            cipher
                .decrypt(&Nonce::from(*nonce), ct)
                .map_err(|_| SecretError::Corrupt)?,
        );
        let src: &[u8; N] = plaintext.as_slice().try_into().map_err(|_| SecretError::Corrupt)?;
        let mut bytes = Box::new([0u8; N]);
        for (dst, b) in bytes.iter_mut().zip(src) {
            *dst = *b;
        }
        Ok(Exposed { bytes })
    }

    /// A secret that never opens, for tests of the failure paths.
    #[doc(hidden)]
    pub fn corrupt_for_tests() -> Self {
        Self {
            inner: Arc::new(Sealed { key: Box::new([0u8; 32]), payload: Vec::new() }),
        }
    }
}

/// The key lives on the heap from the start; a failed seal zeroes it on drop.
fn seal_with<const N: usize, R: TryRng>(bytes: &[u8; N], rng: &mut R) -> Result<Sealed, SecretError> {
    let mut sealed = Sealed { key: Box::new([0u8; 32]), payload: Vec::new() };
    let mut nonce = [0u8; NONCE_LEN];
    rng.try_fill_bytes(&mut *sealed.key).map_err(|_| SecretError::Rng)?;
    rng.try_fill_bytes(&mut nonce).map_err(|_| SecretError::Rng)?;
    let ciphertext = Aes256Gcm::new((&*sealed.key).into())
        .encrypt(&Nonce::from(nonce), bytes.as_slice())
        .map_err(|_| SecretError::Seal)?;
    sealed.payload.reserve_exact(NONCE_LEN.saturating_add(ciphertext.len()));
    sealed.payload.extend_from_slice(&nonce);
    sealed.payload.extend_from_slice(&ciphertext);
    Ok(sealed)
}

impl<const N: usize> fmt::Debug for Secret<N> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Secret<{N}>(sealed)")
    }
}

/// Decrypted view of a [`Secret`]; zeroes its buffer on drop.
pub struct Exposed<const N: usize> {
    bytes: Box<[u8; N]>,
}

impl<const N: usize> Deref for Exposed<N> {
    type Target = [u8; N];
    fn deref(&self) -> &[u8; N] {
        &self.bytes
    }
}

impl<const N: usize> Drop for Exposed<N> {
    fn drop(&mut self) {
        (*self.bytes).zeroize();
    }
}

impl<const N: usize> fmt::Debug for Exposed<N> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Exposed<{N}>(..)")
    }
}

/// Sealed composite 2-of-2 (`ECDSA P-384 + FIPS 204 ML-DSA-65`) party key material.
/// Operational private keys are always present; root private keys are optional so they can be
/// detached to cold storage (`cloud-agent key detach-root`) while root SPKIs stay pinned.
#[derive(Clone, Debug)]
pub struct CompositeSealedKey {
    pub op_p384: Secret<48>,
    pub op_mldsa65: Box<SealedPartyKey>,
    pub root_p384_spki: [u8; message_signing::P384_SPKI_LEN],
    pub root_mldsa65_spki: [u8; message_signing::ML_DSA_65_SPKI_LEN],
    pub root_p384: Option<Secret<48>>,
    pub root_mldsa65: Option<Box<SealedPartyKey>>,
}

/// Sealed private key material for a Canton external party (Ed25519, NIST P-384, ML-DSA-65, or Composite P-384+ML-DSA-65).
#[derive(Clone, Debug)]
pub enum SealedPartyKey {
    /// 32-byte Ed25519 signing seed.
    Ed25519(Secret<32>),
    /// 48-byte NIST P-384 (secp384r1) private scalar.
    EcP384(Secret<48>),
    /// 32-byte FIPS 204 ML-DSA-65 seed.
    MlDsa65Seed(Secret<32>),
    /// 4032-byte FIPS 204 ML-DSA-65 expanded secret key (for expandedKey-only RFC 9881 PKCS#8 keys).
    MlDsa65Expanded(Secret<{ message_signing::ML_DSA_65_RAW_SK_LEN }>),
    /// Composite 2-of-2 (`ECDSA P-384 + FIPS 204 ML-DSA-65`) operational + optional root keys.
    CompositeP384MlDsa65(Box<CompositeSealedKey>),
    /// A composite party whose operational keys the operational signer holds; no secret here.
    RemoteCompositeP384MlDsa65(std::sync::Arc<crate::signer::RemoteComposite>),
}

impl SealedPartyKey {
    /// Seal a 32-byte Ed25519 seed; zeroes `seed` before returning.
    pub fn seal_ed25519(seed: &mut [u8; 32]) -> Result<Self, SecretError> {
        Secret::seal(seed).map(Self::Ed25519)
    }

    /// Seal a 48-byte NIST P-384 private scalar; zeroes `scalar` before returning.
    pub fn seal_p384(scalar: &mut [u8; 48]) -> Result<Self, SecretError> {
        Secret::seal(scalar).map(Self::EcP384)
    }

    /// Seal a 32-byte FIPS 204 ML-DSA-65 seed; zeroes `seed` before returning.
    pub fn seal_ml_dsa_65_seed(seed: &mut [u8; 32]) -> Result<Self, SecretError> {
        Secret::seal(seed).map(Self::MlDsa65Seed)
    }

    /// Seal a 4032-byte FIPS 204 ML-DSA-65 expanded secret key; zeroes `expanded` before returning.
    pub fn seal_ml_dsa_65_expanded(
        expanded: &mut [u8; message_signing::ML_DSA_65_RAW_SK_LEN],
    ) -> Result<Self, SecretError> {
        Secret::seal(expanded).map(Self::MlDsa65Expanded)
    }

    /// Wrap sealed composite 2-of-2 operational + optional root key material.
    pub fn from_composite(composite: CompositeSealedKey) -> Self {
        Self::CompositeP384MlDsa65(Box::new(composite))
    }

    /// True if this key is a composite 2-of-2 (`P-384 + ML-DSA-65`) party keyset.
    pub fn is_composite(&self) -> bool {
        matches!(
            self,
            Self::CompositeP384MlDsa65(_) | Self::RemoteCompositeP384MlDsa65(_)
        )
    }

    /// Agent key mode (single algorithm or composite 2-of-2).
    pub fn key_mode(&self) -> message_signing::AgentKeyMode {
        match self {
            Self::Ed25519(_) => message_signing::AgentKeyMode::Single(message_signing::PartyKeySpec::Ed25519),
            Self::EcP384(_) => message_signing::AgentKeyMode::Single(message_signing::PartyKeySpec::EcP384),
            Self::MlDsa65Seed(_) | Self::MlDsa65Expanded(_) => {
                message_signing::AgentKeyMode::Single(message_signing::PartyKeySpec::MlDsa65)
            }
            Self::CompositeP384MlDsa65(_) | Self::RemoteCompositeP384MlDsa65(_) => {
                message_signing::AgentKeyMode::CompositeP384MlDsa65
            }
        }
    }

    /// Key algorithm specification for this sealed key.
    pub fn key_spec(&self) -> message_signing::PartyKeySpec {
        match self {
            Self::Ed25519(_) => message_signing::PartyKeySpec::Ed25519,
            Self::EcP384(_) => message_signing::PartyKeySpec::EcP384,
            Self::MlDsa65Seed(_)
            | Self::MlDsa65Expanded(_)
            | Self::CompositeP384MlDsa65(_)
            | Self::RemoteCompositeP384MlDsa65(_) => message_signing::PartyKeySpec::MlDsa65,
        }
    }

    /// A sealed key that never opens, for tests of failure paths.
    #[doc(hidden)]
    pub fn corrupt_for_tests() -> Self {
        Self::Ed25519(Secret::corrupt_for_tests())
    }
}

impl From<Secret<32>> for SealedPartyKey {
    fn from(secret: Secret<32>) -> Self {
        Self::Ed25519(secret)
    }
}

/// Conversion into a [`SealedPartyKey`] so callers holding either a legacy
/// `Secret<32>` or a `SealedPartyKey` work seamlessly with signer APIs.
pub trait IntoSealedPartyKey {
    fn to_sealed_party_key(&self) -> SealedPartyKey;
}

impl IntoSealedPartyKey for SealedPartyKey {
    fn to_sealed_party_key(&self) -> SealedPartyKey {
        self.clone()
    }
}

impl IntoSealedPartyKey for Secret<32> {
    fn to_sealed_party_key(&self) -> SealedPartyKey {
        SealedPartyKey::Ed25519(self.clone())
    }
}

impl<T: IntoSealedPartyKey + ?Sized> IntoSealedPartyKey for &T {
    fn to_sealed_party_key(&self) -> SealedPartyKey {
        (*self).to_sealed_party_key()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_seal_zeroes_input_and_roundtrips() {
        let payload = test_keys::dummy::<32>("secret.roundtrip");
        let mut input = payload;
        let secret: Secret<32> = Secret::seal(&mut input).unwrap();
        assert_eq!(input, [0u8; 32]);
        assert_eq!(&*secret.expose().unwrap(), &payload);
    }

    #[test]
    fn test_clone_shares_sealed_bytes() {
        let payload = test_keys::dummy::<32>("secret.clone");
        let secret = Secret::seal(&mut { payload }).unwrap();
        let clone = secret.clone();
        drop(secret);
        assert_eq!(&*clone.expose().unwrap(), &payload);
    }

    #[test]
    fn test_seal_roundtrips_other_sizes() {
        let (small_payload, large_payload) = (test_keys::dummy::<16>("small"), test_keys::dummy::<64>("secret.large"));
        let small = Secret::seal(&mut { small_payload }).unwrap();
        assert_eq!(&*small.expose().unwrap(), &small_payload);
        let large = Secret::seal(&mut { large_payload }).unwrap();
        assert_eq!(&*large.expose().unwrap(), &large_payload);
    }

    #[test]
    fn test_debug_is_redacted() {
        let secret = Secret::seal(&mut test_keys::dummy::<32>("secret.debug")).unwrap();
        assert_eq!(format!("{secret:?}"), "Secret<32>(sealed)");
        assert_eq!(format!("{:?}", secret.expose().unwrap()), "Exposed<32>(..)");
    }

    fn with_payload<const N: usize>(from: &Secret<N>, edit: impl FnOnce(&mut Vec<u8>)) -> Secret<N> {
        let mut payload = from.inner.payload.clone();
        edit(&mut payload);
        Secret { inner: Arc::new(Sealed { key: from.inner.key.clone(), payload }) }
    }

    // Truncated, altered or empty sealed buffers are errors, not panics
    #[test]
    fn a_corrupted_secret_does_not_open() {
        let payload = test_keys::dummy::<32>("secret.corrupt");
        let secret: Secret<32> = Secret::seal(&mut { payload }).unwrap();
        let short = with_payload(&secret, |p| p.truncate(NONCE_LEN - 1));
        assert_eq!(short.expose().unwrap_err(), SecretError::Corrupt);
        let flipped = with_payload(&secret, |p| {
            if let Some(b) = p.last_mut() {
                *b ^= 1;
            }
        });
        assert_eq!(flipped.expose().unwrap_err(), SecretError::Corrupt);
        assert_eq!(Secret::<32>::corrupt_for_tests().expose().unwrap_err(), SecretError::Corrupt);
        assert_eq!(&*secret.expose().unwrap(), &payload);
    }

    // A buffer that opens to the wrong length is rejected
    #[test]
    fn a_secret_of_another_size_does_not_open() {
        let small: Secret<16> = Secret::seal(&mut test_keys::dummy::<16>("16_bytes")).unwrap();
        let as_large: Secret<32> = Secret { inner: small.inner.clone() };
        assert_eq!(as_large.expose().unwrap_err(), SecretError::Corrupt);
    }

    struct FailingRng;

    impl TryRng for FailingRng {
        type Error = std::io::Error;

        fn try_next_u32(&mut self) -> Result<u32, Self::Error> {
            Err(std::io::Error::other("no entropy"))
        }
        fn try_next_u64(&mut self) -> Result<u64, Self::Error> {
            Err(std::io::Error::other("no entropy"))
        }
        fn try_fill_bytes(&mut self, _dest: &mut [u8]) -> Result<(), Self::Error> {
            Err(std::io::Error::other("no entropy"))
        }
    }

    // A failing random source is reported instead of panicking
    #[test]
    fn a_failing_random_source_is_an_error() {
        assert_eq!(seal_with(&test_keys::dummy::<32>("secret.failing_rng"), &mut FailingRng).err(), Some(SecretError::Rng));
    }

    #[test]
    fn errors_name_the_failure_and_convert_to_anyhow() {
        let e: anyhow::Error = SecretError::Corrupt.into();
        assert_eq!(e.to_string(), "sealed secret is corrupt");
        assert_eq!(SecretError::Rng.to_string(), "random source failed while sealing a secret");
    }
}
