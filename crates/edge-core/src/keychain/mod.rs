//! API keys live in the OS keychain, never in the app's own files.
//!
//! Config files hold only a flag saying a key exists; the key is looked up
//! by a derived account name when a request is actually made. A missing
//! entry is a normal, recoverable state (the user can re-enter the key) —
//! it never blocks startup.

use std::collections::HashMap;
use std::sync::Mutex;

use thiserror::Error;

pub const SERVICE: &str = "io.github.drodrepos.edgecowork";

#[derive(Debug, Error)]
pub enum SecretError {
    #[error("no key stored for {0}")]
    Missing(String),
    #[error("keychain error: {0}")]
    Backend(String),
}

/// Account name for a model config's API key.
pub fn model_account(config_id: &str) -> String {
    format!("model:{config_id}")
}

/// Account name for a web-search provider's API key.
pub fn search_account(provider_id: &str) -> String {
    format!("search:{provider_id}")
}

pub trait SecretStore: Send + Sync {
    fn get(&self, account: &str) -> Result<String, SecretError>;
    fn set(&self, account: &str, secret: &str) -> Result<(), SecretError>;
    fn delete(&self, account: &str) -> Result<(), SecretError>;
    /// Whether a key exists, without reading it.
    fn has(&self, account: &str) -> bool {
        matches!(self.get(account), Ok(s) if !s.is_empty())
    }
}

/// The real backend: macOS Keychain via the `keyring` crate.
pub struct KeychainStore;

impl KeychainStore {
    fn entry(account: &str) -> Result<keyring::Entry, SecretError> {
        keyring::Entry::new(SERVICE, account).map_err(|e| SecretError::Backend(e.to_string()))
    }
}

impl SecretStore for KeychainStore {
    fn get(&self, account: &str) -> Result<String, SecretError> {
        match Self::entry(account)?.get_password() {
            Ok(s) => Ok(s),
            Err(keyring::Error::NoEntry) => Err(SecretError::Missing(account.to_string())),
            Err(e) => Err(SecretError::Backend(e.to_string())),
        }
    }

    fn set(&self, account: &str, secret: &str) -> Result<(), SecretError> {
        Self::entry(account)?
            .set_password(secret)
            .map_err(|e| SecretError::Backend(e.to_string()))
    }

    fn delete(&self, account: &str) -> Result<(), SecretError> {
        match Self::entry(account)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(SecretError::Backend(e.to_string())),
        }
    }
}

/// In-memory backend so tests never touch the real keychain (which would
/// prompt, and would leak between runs).
#[derive(Default)]
pub struct InMemoryStore {
    entries: Mutex<HashMap<String, String>>,
}

impl InMemoryStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl SecretStore for InMemoryStore {
    fn get(&self, account: &str) -> Result<String, SecretError> {
        self.entries
            .lock()
            .expect("secret store poisoned")
            .get(account)
            .cloned()
            .ok_or_else(|| SecretError::Missing(account.to_string()))
    }

    fn set(&self, account: &str, secret: &str) -> Result<(), SecretError> {
        self.entries
            .lock()
            .expect("secret store poisoned")
            .insert(account.to_string(), secret.to_string());
        Ok(())
    }

    fn delete(&self, account: &str) -> Result<(), SecretError> {
        self.entries
            .lock()
            .expect("secret store poisoned")
            .remove(account);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_names_are_namespaced_per_kind() {
        assert_eq!(model_account("abc"), "model:abc");
        assert_eq!(search_account("brave"), "search:brave");
        // A model config and a search provider sharing an id never collide.
        assert_ne!(model_account("brave"), search_account("brave"));
    }

    #[test]
    fn store_round_trip_and_missing_semantics() {
        let store = InMemoryStore::new();
        let account = model_account("cfg-1");

        assert!(!store.has(&account));
        assert!(matches!(store.get(&account), Err(SecretError::Missing(_))));

        store.set(&account, "sk-test-value").unwrap();
        assert!(store.has(&account));
        assert_eq!(store.get(&account).unwrap(), "sk-test-value");

        store.set(&account, "sk-rotated").unwrap();
        assert_eq!(store.get(&account).unwrap(), "sk-rotated");

        store.delete(&account).unwrap();
        assert!(!store.has(&account));
        // Deleting an absent entry is not an error — it is the desired state.
        store.delete(&account).unwrap();
    }
}
