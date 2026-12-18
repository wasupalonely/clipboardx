//! Encryption at rest for the history database and the image files.
//!
//! One random 256-bit master key (kept in the system keyring, see `key_store`) never
//! touches data directly: two independent subkeys are derived from it with blake3's
//! key-derivation mode, one to encrypt contents and one for keyed hashes (database
//! deduplication keys and image file names), so neither use can weaken the other.
//!
//! Sealed format: `version (1 byte) || nonce (24 bytes) || ciphertext + Poly1305 tag`.
//! XChaCha20-Poly1305's 192-bit nonces are large enough to be drawn at random for
//! every message without any realistic risk of reuse.
//!
//! Associated data binds each ciphertext to where it lives (a database row, an image
//! file and its role), so ciphertexts swapped between places fail to decrypt.

use std::fmt;

use chacha20poly1305::aead::{Aead, Payload};
use chacha20poly1305::{KeyInit, XChaCha20Poly1305, XNonce};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

pub(crate) const KEY_BYTES: usize = 32;
const FORMAT_VERSION: u8 = 1;
const NONCE_BYTES: usize = 24;
const TAG_BYTES: usize = 16;
const HEADER_BYTES: usize = 1 + NONCE_BYTES;

// Changing a context string changes every derived subkey and makes existing data unreadable.
const CONTENT_KEY_CONTEXT: &str = "clipboardx 2026-12 content encryption key v1";
const HASH_KEY_CONTEXT: &str = "clipboardx 2026-12 keyed hash key v1";

const ENTRY_HASH_DOMAIN: &[u8] = b"history entry";
const IMAGE_FILE_HASH_DOMAIN: &[u8] = b"image file";
const ENTRY_AAD_PREFIX: &[u8] = b"clipboardx entry v1";
const IMAGE_FILE_AAD_PREFIX: &[u8] = b"clipboardx image file v1";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CryptoError {
    /// The operating system could not provide random bytes.
    Random(String),
    /// A stored key is not 64 hex digits.
    InvalidKeyEncoding,
    Encrypt,
    /// Too short to hold a header and a tag.
    Truncated,
    UnsupportedFormat {
        version: u8,
    },
    /// Wrong key, tampered bytes or ciphertext moved to another place.
    Decrypt,
}

impl fmt::Display for CryptoError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Random(detail) => write!(formatter, "cannot get random bytes: {detail}"),
            Self::InvalidKeyEncoding => write!(formatter, "the stored key is not 64 hex digits"),
            Self::Encrypt => write!(formatter, "encryption failed"),
            Self::Truncated => write!(formatter, "encrypted data is truncated"),
            Self::UnsupportedFormat { version } => {
                write!(formatter, "unknown encryption format version {version}")
            }
            Self::Decrypt => write!(
                formatter,
                "decryption failed (wrong key, or the data was modified or moved)"
            ),
        }
    }
}

impl std::error::Error for CryptoError {}

/// The history's master key. Wiped from memory when dropped and never printed.
#[derive(Clone, Zeroize, ZeroizeOnDrop)]
pub(crate) struct MasterKey([u8; KEY_BYTES]);

impl MasterKey {
    /// A fresh key from the operating system's secure random generator.
    pub fn generate() -> Result<Self, CryptoError> {
        let mut key = Self([0; KEY_BYTES]);
        getrandom::fill(&mut key.0)
            .map_err(|random_error| CryptoError::Random(random_error.to_string()))?;
        Ok(key)
    }

    #[cfg(test)]
    pub fn from_bytes(bytes: [u8; KEY_BYTES]) -> Self {
        Self(bytes)
    }

    /// Lowercase hex, the form stored in the keyring (which holds text, not bytes).
    pub fn to_hex(&self) -> Zeroizing<String> {
        // Reserved up front so the string never reallocates and leaves copies behind.
        let mut hex = Zeroizing::new(String::with_capacity(KEY_BYTES * 2));
        for byte in self.0 {
            hex.push(hex_digit(byte >> 4));
            hex.push(hex_digit(byte & 0x0f));
        }
        hex
    }

    pub fn from_hex(hex: &str) -> Result<Self, CryptoError> {
        let digits = hex.trim().as_bytes();
        if digits.len() != KEY_BYTES * 2 {
            return Err(CryptoError::InvalidKeyEncoding);
        }
        let mut key = Self([0; KEY_BYTES]);
        let (pairs, _) = digits.as_chunks::<2>();
        for (slot, [high, low]) in key.0.iter_mut().zip(pairs) {
            let high = hex_value(*high).ok_or(CryptoError::InvalidKeyEncoding)?;
            let low = hex_value(*low).ok_or(CryptoError::InvalidKeyEncoding)?;
            *slot = (high << 4) | low;
        }
        Ok(key)
    }

    /// Whether both keys are the same; used to verify a key read back from the keyring.
    pub fn same_as(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl fmt::Debug for MasterKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("MasterKey(<redacted>)")
    }
}

fn hex_digit(nibble: u8) -> char {
    char::from(b"0123456789abcdef"[usize::from(nibble & 0x0f)])
}

fn hex_value(digit: u8) -> Option<u8> {
    match digit {
        b'0'..=b'9' => Some(digit - b'0'),
        b'a'..=b'f' => Some(digit - b'a' + 10),
        b'A'..=b'F' => Some(digit - b'A' + 10),
        _ => None,
    }
}

/// Subkeys derived from the master key; encrypts, decrypts and computes keyed hashes.
pub(crate) struct Cipher {
    content_key: Zeroizing<[u8; KEY_BYTES]>,
    hash_key: Zeroizing<[u8; KEY_BYTES]>,
}

impl fmt::Debug for Cipher {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Cipher(<redacted>)")
    }
}

impl Cipher {
    pub fn new(master_key: &MasterKey) -> Self {
        Self {
            content_key: Zeroizing::new(blake3::derive_key(CONTENT_KEY_CONTEXT, &master_key.0)),
            hash_key: Zeroizing::new(blake3::derive_key(HASH_KEY_CONTEXT, &master_key.0)),
        }
    }

    /// Encrypts `plaintext` bound to `associated_data`, with a fresh random nonce.
    pub fn seal(&self, plaintext: &[u8], associated_data: &[u8]) -> Result<Vec<u8>, CryptoError> {
        let mut nonce_bytes = [0u8; NONCE_BYTES];
        getrandom::fill(&mut nonce_bytes)
            .map_err(|random_error| CryptoError::Random(random_error.to_string()))?;
        let ciphertext = self
            .aead()?
            .encrypt(
                &XNonce::from(nonce_bytes),
                Payload {
                    msg: plaintext,
                    aad: associated_data,
                },
            )
            .map_err(|_| CryptoError::Encrypt)?;

        let mut sealed = Vec::with_capacity(HEADER_BYTES + ciphertext.len());
        sealed.push(FORMAT_VERSION);
        sealed.extend_from_slice(&nonce_bytes);
        sealed.extend_from_slice(&ciphertext);
        Ok(sealed)
    }

    /// Decrypts what `seal` produced with the same `associated_data`.
    pub fn open(&self, sealed: &[u8], associated_data: &[u8]) -> Result<Vec<u8>, CryptoError> {
        if sealed.len() < HEADER_BYTES + TAG_BYTES {
            return Err(CryptoError::Truncated);
        }
        let (header, ciphertext) = sealed.split_at(HEADER_BYTES);
        if header[0] != FORMAT_VERSION {
            return Err(CryptoError::UnsupportedFormat { version: header[0] });
        }
        let mut nonce_bytes = [0u8; NONCE_BYTES];
        nonce_bytes.copy_from_slice(&header[1..]);
        self.aead()?
            .decrypt(
                &XNonce::from(nonce_bytes),
                Payload {
                    msg: ciphertext,
                    aad: associated_data,
                },
            )
            .map_err(|_| CryptoError::Decrypt)
    }

    /// Keyed fingerprint stored in the database instead of the plain content hash:
    /// equal contents still match (deduplication), but the hash reveals nothing
    /// without the key.
    pub fn entry_key(&self, content_hash: &[u8; 32]) -> [u8; 32] {
        self.keyed_hash(ENTRY_HASH_DOMAIN, content_hash)
    }

    /// Hex file name stem for an image, so its pixel hash is not visible on disk.
    pub fn image_file_stem(&self, image_id: &str) -> String {
        let keyed = self.keyed_hash(IMAGE_FILE_HASH_DOMAIN, image_id.as_bytes());
        keyed.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    fn keyed_hash(&self, domain: &[u8], data: &[u8]) -> [u8; 32] {
        // Domains are fixed constants without NUL bytes, so `domain || 0 || data` is unambiguous.
        let mut hasher = blake3::Hasher::new_keyed(&self.hash_key);
        hasher.update(domain);
        hasher.update(&[0]);
        hasher.update(data);
        *hasher.finalize().as_bytes()
    }

    fn aead(&self) -> Result<XChaCha20Poly1305, CryptoError> {
        XChaCha20Poly1305::new_from_slice(self.content_key.as_slice())
            .map_err(|_| CryptoError::Encrypt)
    }
}

/// Associated data of a database row: its kind and keyed fingerprint.
pub(crate) fn entry_aad(kind: &str, entry_key: &[u8; 32]) -> Vec<u8> {
    let mut aad = Vec::with_capacity(ENTRY_AAD_PREFIX.len() + kind.len() + 34);
    aad.extend_from_slice(ENTRY_AAD_PREFIX);
    aad.push(0);
    aad.extend_from_slice(kind.as_bytes());
    aad.push(0);
    aad.extend_from_slice(entry_key);
    aad
}

/// Associated data of an image file: its role (full image or thumbnail) and keyed name.
pub(crate) fn image_file_aad(role: &str, file_stem: &str) -> Vec<u8> {
    let mut aad = Vec::with_capacity(IMAGE_FILE_AAD_PREFIX.len() + role.len() + 66);
    aad.extend_from_slice(IMAGE_FILE_AAD_PREFIX);
    aad.push(0);
    aad.extend_from_slice(role.as_bytes());
    aad.push(0);
    aad.extend_from_slice(file_stem.as_bytes());
    aad
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn test_key() -> MasterKey {
        MasterKey::from_bytes([7; KEY_BYTES])
    }

    fn cipher() -> Cipher {
        Cipher::new(&test_key())
    }

    #[test]
    fn sealed_data_opens_back_to_the_plaintext() {
        let sealed = cipher().seal(b"hello clipboard", b"place").unwrap();

        assert_eq!(
            cipher().open(&sealed, b"place").unwrap(),
            b"hello clipboard"
        );
        assert_eq!(sealed[0], FORMAT_VERSION);
        assert_eq!(
            sealed.len(),
            HEADER_BYTES + b"hello clipboard".len() + TAG_BYTES
        );
    }

    #[test]
    fn equal_plaintexts_get_different_nonces_and_ciphertexts() {
        let first = cipher().seal(b"same", b"aad").unwrap();
        let second = cipher().seal(b"same", b"aad").unwrap();

        assert_ne!(first[1..HEADER_BYTES], second[1..HEADER_BYTES]);
        assert_ne!(first, second);
    }

    #[test]
    fn tampered_ciphertext_fails_to_open() {
        let mut sealed = cipher().seal(b"hello", b"aad").unwrap();
        let last = sealed.len() - 1;
        sealed[last] ^= 0x01;

        assert_eq!(cipher().open(&sealed, b"aad"), Err(CryptoError::Decrypt));
    }

    #[test]
    fn wrong_key_fails_to_open() {
        let sealed = cipher().seal(b"hello", b"aad").unwrap();
        let other = Cipher::new(&MasterKey::from_bytes([8; KEY_BYTES]));

        assert_eq!(other.open(&sealed, b"aad"), Err(CryptoError::Decrypt));
    }

    #[test]
    fn ciphertext_moved_to_another_place_fails_to_open() {
        let sealed = cipher()
            .seal(b"hello", &entry_aad("text", &[1; 32]))
            .unwrap();

        assert_eq!(
            cipher().open(&sealed, &entry_aad("text", &[2; 32])),
            Err(CryptoError::Decrypt)
        );
        assert_eq!(
            cipher().open(&sealed, &entry_aad("image", &[1; 32])),
            Err(CryptoError::Decrypt)
        );
    }

    #[test]
    fn truncated_or_unknown_format_is_an_error_not_a_panic() {
        assert_eq!(cipher().open(b"", b""), Err(CryptoError::Truncated));
        let mut sealed = cipher().seal(b"x", b"").unwrap();
        sealed[0] = 9;

        assert_eq!(
            cipher().open(&sealed, b""),
            Err(CryptoError::UnsupportedFormat { version: 9 })
        );
    }

    #[test]
    fn keyed_hashes_are_stable_per_key_and_differ_from_the_plain_hash() {
        let content_hash = crate::domain::history::content_hash("hello");

        assert_eq!(
            cipher().entry_key(&content_hash),
            cipher().entry_key(&content_hash)
        );
        assert_ne!(cipher().entry_key(&content_hash), content_hash);
        let other = Cipher::new(&MasterKey::from_bytes([8; KEY_BYTES]));
        assert_ne!(
            other.entry_key(&content_hash),
            cipher().entry_key(&content_hash)
        );
        let stem = cipher().image_file_stem(&"ab".repeat(32));
        assert_eq!(stem.len(), 64);
        assert_ne!(stem, "ab".repeat(32));
    }

    #[test]
    fn key_hex_round_trips_and_rejects_garbage() {
        let key = MasterKey::generate().unwrap();

        let decoded = MasterKey::from_hex(&key.to_hex()).unwrap();

        assert!(decoded.same_as(&key));
        assert_eq!(key.to_hex().len(), 64);
        assert!(MasterKey::from_hex("zz").is_err());
        assert!(MasterKey::from_hex(&"g".repeat(64)).is_err());
    }

    #[test]
    fn generated_keys_differ_and_debug_output_hides_the_key() {
        let first = MasterKey::generate().unwrap();
        let second = MasterKey::generate().unwrap();

        assert!(!first.same_as(&second));
        let printed = format!("{first:?} {:?}", Cipher::new(&first));
        assert!(!printed.contains(first.to_hex().as_str()), "{printed}");
        assert!(printed.contains("redacted"));
    }
}
