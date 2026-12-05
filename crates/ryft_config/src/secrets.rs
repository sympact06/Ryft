#[cfg(windows)]
mod windows;

use std::{collections::HashMap, sync::Mutex};

use crate::ConfigError;

#[cfg(windows)]
pub use windows::WindowsProtectedSecretStore;

const KEYCHAIN_SERVICE: &str = "dev.ryft.Ryft";

pub trait SecretStore: Send + Sync {
    fn get(&self, key: &SecretKey) -> Result<Option<String>, ConfigError>;
    fn set(&self, key: &SecretKey, secret: &str) -> Result<(), ConfigError>;
    fn delete(&self, key: &SecretKey) -> Result<(), ConfigError>;

    /// Remove any old backing-store copy when signing out but retaining registration metadata.
    fn delete_legacy(&self, _key: &SecretKey) -> Result<(), ConfigError> {
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SecretKey {
    pub profile_id: String,
    pub host: String,
    pub username: String,
}

impl SecretKey {
    fn account(&self) -> String {
        format!("https:{}:{}:{}", self.profile_id, self.host, self.username)
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct KeyringSecretStore;

impl KeyringSecretStore {
    fn entry(key: &SecretKey) -> Result<keyring::Entry, ConfigError> {
        keyring::Entry::new(KEYCHAIN_SERVICE, &key.account()).map_err(keychain_error)
    }
}

impl SecretStore for KeyringSecretStore {
    fn get(&self, key: &SecretKey) -> Result<Option<String>, ConfigError> {
        match Self::entry(key)?.get_password() {
            Ok(secret) => Ok(Some(secret)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(error) => Err(keychain_error(error)),
        }
    }

    fn set(&self, key: &SecretKey, secret: &str) -> Result<(), ConfigError> {
        Self::entry(key)?
            .set_password(secret)
            .map_err(keychain_error)
    }

    fn delete(&self, key: &SecretKey) -> Result<(), ConfigError> {
        match Self::entry(key)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(error) => Err(keychain_error(error)),
        }
    }
}

fn keychain_error(error: keyring::Error) -> ConfigError {
    ConfigError::Keychain(error.to_string())
}

/// Remembers what the wrapped store returned for the life of the process.
/// Each keychain read can make macOS ask for permission, so this keeps it to
/// at most one prompt per secret per launch.
#[derive(Debug, Default)]
pub struct CachedSecretStore<S> {
    inner: S,
    cache: Mutex<HashMap<SecretKey, Option<String>>>,
}

impl<S> CachedSecretStore<S> {
    pub fn new(inner: S) -> Self {
        Self {
            inner,
            cache: Mutex::default(),
        }
    }

    fn cache(&self) -> std::sync::MutexGuard<'_, HashMap<SecretKey, Option<String>>> {
        self.cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl<S: SecretStore> SecretStore for CachedSecretStore<S> {
    fn get(&self, key: &SecretKey) -> Result<Option<String>, ConfigError> {
        if let Some(secret) = self.cache().get(key) {
            return Ok(secret.clone());
        }
        let secret = self.inner.get(key)?;
        self.cache().insert(key.clone(), secret.clone());
        Ok(secret)
    }

    fn set(&self, key: &SecretKey, secret: &str) -> Result<(), ConfigError> {
        self.inner.set(key, secret)?;
        self.cache().insert(key.clone(), Some(secret.to_string()));
        Ok(())
    }

    fn delete(&self, key: &SecretKey) -> Result<(), ConfigError> {
        self.inner.delete(key)?;
        self.cache().insert(key.clone(), None);
        Ok(())
    }
}

#[derive(Debug, Default)]
pub struct MemorySecretStore {
    secrets: Mutex<HashMap<SecretKey, String>>,
}

impl MemorySecretStore {
    fn secrets(&self) -> std::sync::MutexGuard<'_, HashMap<SecretKey, String>> {
        self.secrets
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl SecretStore for MemorySecretStore {
    fn get(&self, key: &SecretKey) -> Result<Option<String>, ConfigError> {
        Ok(self.secrets().get(key).cloned())
    }

    fn set(&self, key: &SecretKey, secret: &str) -> Result<(), ConfigError> {
        self.secrets().insert(key.clone(), secret.to_string());
        Ok(())
    }

    fn delete(&self, key: &SecretKey) -> Result<(), ConfigError> {
        self.secrets().remove(key);
        Ok(())
    }
}
