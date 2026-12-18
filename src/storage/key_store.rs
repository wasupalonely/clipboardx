//! Where the history's master key lives: the system keyring (Secret Service on Linux,
//! shown as "Passwords and Keys" / "Contraseñas y claves" in GNOME).
//!
//! The key is never written to a file. If the keyring cannot be reached the daemon
//! refuses to start instead of falling back to plaintext (fail closed).

use std::fmt;

use zeroize::Zeroizing;

use crate::storage::crypto::{CryptoError, MasterKey};

pub(crate) const KEYRING_SERVICE: &str = "clipboardx";
pub(crate) const KEYRING_ACCOUNT: &str = "history-encryption-key";

#[derive(Debug)]
pub(crate) enum KeyError {
    /// The keyring could not be reached, is locked, or refused the operation.
    Unavailable(String),
    /// The keyring holds something under our name that is not a valid key.
    Corrupt,
    /// The history is already encrypted but the keyring has no key for it.
    Missing,
    /// The keyring did not give back the key that was just stored.
    ReadbackMismatch,
    Generate(CryptoError),
}

impl fmt::Display for KeyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable(detail) => write!(
                formatter,
                "cannot access the system keyring (Secret Service): {detail}. \
                 Is gnome-keyring running and unlocked?"
            ),
            Self::Corrupt => write!(
                formatter,
                "the system keyring entry \"{KEYRING_SERVICE}\" / \"{KEYRING_ACCOUNT}\" \
                 does not hold a valid clipboardx key; refusing to start"
            ),
            Self::Missing => write!(
                formatter,
                "the history is encrypted, but its key (\"{KEYRING_SERVICE}\" / \
                 \"{KEYRING_ACCOUNT}\") is missing from the system keyring, so it cannot \
                 be read. Restore the key, or delete the history directory to start over"
            ),
            Self::ReadbackMismatch => write!(
                formatter,
                "the system keyring did not return the key just stored; refusing to \
                 encrypt the history with a key that could be lost"
            ),
            Self::Generate(source) => write!(formatter, "cannot create a history key: {source}"),
        }
    }
}

impl std::error::Error for KeyError {}

/// Loads and stores the master key; a port so tests never touch the real keyring.
pub(crate) trait KeySource {
    /// The stored key, or `None` when there is none yet.
    fn load(&self) -> Result<Option<MasterKey>, KeyError>;
    fn store(&self, key: &MasterKey) -> Result<(), KeyError>;
}

/// Picks the key for a history database.
///
/// `history_is_encrypted` must be true when the database already holds ciphertext:
/// a new key would make that data unreadable forever, so a missing key is an error.
/// Otherwise a missing key is created, stored, and read back before anything uses it,
/// so data is never encrypted with a key the keyring did not really keep.
pub(crate) fn resolve_key(
    source: &dyn KeySource,
    history_is_encrypted: bool,
) -> Result<MasterKey, KeyError> {
    match source.load()? {
        Some(key) => Ok(key),
        None if history_is_encrypted => Err(KeyError::Missing),
        None => create_key(source),
    }
}

fn create_key(source: &dyn KeySource) -> Result<MasterKey, KeyError> {
    let key = MasterKey::generate().map_err(KeyError::Generate)?;
    source.store(&key)?;
    match source.load()? {
        Some(stored) if stored.same_as(&key) => Ok(key),
        _ => Err(KeyError::ReadbackMismatch),
    }
}

/// The real key source: the user's login keyring through the Secret Service API.
pub(crate) struct KeyringKeySource;

impl KeyringKeySource {
    fn entry() -> Result<keyring::Entry, KeyError> {
        keyring::Entry::new(KEYRING_SERVICE, KEYRING_ACCOUNT).map_err(unavailable)
    }
}

fn unavailable(keyring_error: keyring::Error) -> KeyError {
    KeyError::Unavailable(keyring_error.to_string())
}

impl KeySource for KeyringKeySource {
    fn load(&self) -> Result<Option<MasterKey>, KeyError> {
        match Self::entry()?.get_password() {
            Ok(hex) => {
                let hex = Zeroizing::new(hex);
                MasterKey::from_hex(&hex)
                    .map(Some)
                    .map_err(|_| KeyError::Corrupt)
            }
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(keyring_error) => Err(unavailable(keyring_error)),
        }
    }

    fn store(&self, key: &MasterKey) -> Result<(), KeyError> {
        Self::entry()?
            .set_password(&key.to_hex())
            .map_err(unavailable)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::Mutex;

    /// An in-memory keyring. Holds hex text like the real one, and can be told to fail.
    #[derive(Default)]
    pub(crate) struct MemoryKeySource {
        pub(crate) stored_hex: Mutex<Option<String>>,
        pub(crate) fail_load: bool,
        pub(crate) fail_store: bool,
        /// Accepts stores but keeps nothing, like a keyring that silently drops writes.
        pub(crate) drop_stores: bool,
    }

    impl MemoryKeySource {
        pub(crate) fn with_key(key: &MasterKey) -> Self {
            Self {
                stored_hex: Mutex::new(Some(key.to_hex().to_string())),
                ..Self::default()
            }
        }

        pub(crate) fn stored_key(&self) -> Option<MasterKey> {
            let stored = self.stored_hex.lock().unwrap();
            stored
                .as_deref()
                .map(|hex| MasterKey::from_hex(hex).unwrap())
        }
    }

    impl KeySource for MemoryKeySource {
        fn load(&self) -> Result<Option<MasterKey>, KeyError> {
            if self.fail_load {
                return Err(KeyError::Unavailable("the keyring is locked".into()));
            }
            Ok(self.stored_key())
        }

        fn store(&self, key: &MasterKey) -> Result<(), KeyError> {
            if self.fail_store {
                return Err(KeyError::Unavailable("write refused".into()));
            }
            if !self.drop_stores {
                *self.stored_hex.lock().unwrap() = Some(key.to_hex().to_string());
            }
            Ok(())
        }
    }

    #[test]
    fn missing_key_for_plaintext_history_is_generated_stored_and_returned() {
        let source = MemoryKeySource::default();

        let key = resolve_key(&source, false).unwrap();

        assert!(source.stored_key().unwrap().same_as(&key));
    }

    #[test]
    fn existing_key_is_reused() {
        let existing = crate::storage::crypto::tests::test_key();
        let source = MemoryKeySource::with_key(&existing);

        assert!(resolve_key(&source, true).unwrap().same_as(&existing));
        assert!(resolve_key(&source, false).unwrap().same_as(&existing));
    }

    #[test]
    fn missing_key_for_encrypted_history_is_refused_without_creating_one() {
        let source = MemoryKeySource::default();

        let refused = resolve_key(&source, true).unwrap_err();

        assert!(matches!(refused, KeyError::Missing));
        assert!(source.stored_key().is_none());
    }

    #[test]
    fn keyring_failures_are_reported_with_a_clear_message() {
        let locked = MemoryKeySource {
            fail_load: true,
            ..MemoryKeySource::default()
        };
        let read_only = MemoryKeySource {
            fail_store: true,
            ..MemoryKeySource::default()
        };

        let load_error = resolve_key(&locked, false).unwrap_err();
        let store_error = resolve_key(&read_only, false).unwrap_err();

        assert!(matches!(load_error, KeyError::Unavailable(_)));
        assert!(matches!(store_error, KeyError::Unavailable(_)));
        let message = load_error.to_string();
        assert!(
            message.starts_with("cannot access the system keyring (Secret Service)"),
            "{message}"
        );
        assert!(message.contains("Is gnome-keyring running and unlocked?"));
    }

    #[test]
    fn key_the_keyring_did_not_keep_is_never_used() {
        let forgetful = MemoryKeySource {
            drop_stores: true,
            ..MemoryKeySource::default()
        };

        assert!(matches!(
            resolve_key(&forgetful, false),
            Err(KeyError::ReadbackMismatch)
        ));
    }
}
