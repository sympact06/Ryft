mod private_file;

use std::{
    fs,
    io::{self, Write as _},
    path::{Path, PathBuf},
    ptr, slice,
};

use sha2::{Digest as _, Sha256};
use windows_sys::Win32::{
    Foundation::LocalFree,
    Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
    },
};
use zeroize::Zeroize;

use super::{KeyringSecretStore, SecretKey, SecretStore};
use crate::ConfigError;

const RECORD: &str = "session.dpapi";

/// Stores secrets too large for Credential Manager using Windows user-scoped DPAPI.
pub struct WindowsProtectedSecretStore {
    directory: PathBuf,
    legacy: Box<dyn SecretStore>,
}

impl WindowsProtectedSecretStore {
    pub fn new(directory: PathBuf) -> Self {
        Self {
            directory,
            legacy: Box::new(KeyringSecretStore),
        }
    }

    fn path(&self, account: &str) -> PathBuf {
        let digest: String = Sha256::digest(account)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        self.directory.join(digest).with_extension("dpapi")
    }
}

impl SecretStore for WindowsProtectedSecretStore {
    fn get(&self, key: &SecretKey) -> Result<Option<String>, ConfigError> {
        let account = key.account();
        let directory = self.path(&account);
        let ciphertext = match fs::read(directory.join(RECORD)) {
            Ok(ciphertext) => ciphertext,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // The directory is also a tombstone. Once the file store owns a
                // registration, a missing record must never restore legacy tokens.
                return if directory.try_exists()? {
                    Ok(None)
                } else {
                    self.legacy.get(key)
                };
            }
            Err(error) => return Err(error.into()),
        };
        let plaintext = dpapi(&ciphertext, account.as_bytes(), false)?;
        let secret = std::str::from_utf8(plaintext.as_slice())
            .map_err(|error| ConfigError::Keychain(error.to_string()))?;
        Ok(Some(secret.to_owned()))
    }

    fn set(&self, key: &SecretKey, secret: &str) -> Result<(), ConfigError> {
        let account = key.account();
        let ciphertext = dpapi(secret.as_bytes(), account.as_bytes(), true)?;
        fs::create_dir_all(&self.directory)?;
        let directory = self.path(&account);
        if directory.try_exists()? {
            save_record(&directory, ciphertext.as_slice())?;
        } else {
            // Publish the first record and its authority marker together. A
            // failed migration must not hide the only readable legacy record.
            let staging = tempfile::tempdir_in(&self.directory)?;
            save_record(staging.path(), ciphertext.as_slice())?;
            fs::rename(staging.path(), &directory)?;
        }
        if self.delete_legacy(key).is_err() {
            tracing::warn!(
                "Could not remove a legacy Windows credential after saving its replacement"
            );
        }
        Ok(())
    }

    fn delete(&self, key: &SecretKey) -> Result<(), ConfigError> {
        let directory = self.path(&key.account());
        let local = fs::create_dir_all(&directory).and_then(|()| {
            match fs::remove_file(directory.join(RECORD)) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error),
            }
        });
        let legacy = self.delete_legacy(key);
        local?;
        legacy
    }

    fn delete_legacy(&self, key: &SecretKey) -> Result<(), ConfigError> {
        self.legacy.delete(key)
    }
}

fn save_record(directory: &Path, ciphertext: &[u8]) -> io::Result<()> {
    let mut file = private_file::new_in(directory)?;
    file.write_all(ciphertext)?;
    file.as_file().sync_all()?;
    // A rotating token must replace the whole session in one operation.
    file.persist(directory.join(RECORD))
        .map_err(|error| error.error)?;
    Ok(())
}

struct DpapiOutput(CRYPT_INTEGER_BLOB);

impl DpapiOutput {
    fn as_slice(&self) -> &[u8] {
        if self.0.cbData == 0 {
            return &[];
        }
        // SAFETY: On success DPAPI returns an allocation of cbData bytes owned by self.
        unsafe { slice::from_raw_parts(self.0.pbData, self.0.cbData as usize) }
    }
}

impl Drop for DpapiOutput {
    fn drop(&mut self) {
        if !self.0.pbData.is_null() {
            // SAFETY: DPAPI allocates the output with LocalAlloc and transfers its ownership.
            unsafe {
                if let Ok(length) = isize::try_from(self.0.cbData) {
                    slice::from_raw_parts_mut(self.0.pbData, length as usize).zeroize();
                }
                let _previous = LocalFree(self.0.pbData.cast());
            }
        }
    }
}

fn dpapi(data: &[u8], account: &[u8], encrypt: bool) -> Result<DpapiOutput, ConfigError> {
    let blob = |bytes: &[u8]| -> Result<_, ConfigError> {
        Ok(CRYPT_INTEGER_BLOB {
            cbData: u32::try_from(bytes.len())
                .map_err(|_| ConfigError::Keychain("Credential data too large".into()))?,
            pbData: bytes.as_ptr().cast_mut(),
        })
    };
    let input = blob(data)?;
    // Bind the ciphertext to its profile and registration, not just to the Windows user.
    let entropy = blob(account)?;
    let mut output = CRYPT_INTEGER_BLOB::default();
    // SAFETY: DPAPI reads the two input blobs only. The slices and writable output
    // remain live for the call, and every unused optional pointer is null.
    let success = unsafe {
        if encrypt {
            CryptProtectData(
                &input,
                ptr::null(),
                &entropy,
                ptr::null(),
                ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        } else {
            CryptUnprotectData(
                &input,
                ptr::null_mut(),
                &entropy,
                ptr::null(),
                ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        }
    };
    if success == 0 {
        return Err(ConfigError::Keychain(
            io::Error::last_os_error().to_string(),
        ));
    }
    let output = DpapiOutput(output);
    if isize::try_from(output.0.cbData).is_err() {
        return Err(ConfigError::Keychain("Credential data too large".into()));
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_session_replaces_legacy_credential_and_can_be_removed() {
        let directory = tempfile::tempdir().unwrap();
        let store = WindowsProtectedSecretStore::new(directory.path().to_owned());
        let key = SecretKey {
            profile_id: "test".into(),
            host: "ai:openai".into(),
            username: uuid::Uuid::new_v4().to_string(),
        };
        let secret = format!(
            "{{\"access_token\":\"{}\"}}",
            "synthetic-token-".repeat(250)
        );
        assert!(KeyringSecretStore.set(&key, &secret).is_err());
        KeyringSecretStore.set(&key, "legacy session").unwrap();
        assert_eq!(store.get(&key).unwrap().as_deref(), Some("legacy session"));

        store.set(&key, &secret).unwrap();
        let stored = fs::read(store.path(&key.account()).join(RECORD)).unwrap();
        assert!(!stored.windows(16).any(|bytes| bytes == b"synthetic-token-"));
        assert_eq!(KeyringSecretStore.get(&key).unwrap(), None);
        assert_eq!(store.get(&key).unwrap().as_deref(), Some(secret.as_str()));

        store.set(&key, "signed-out registration").unwrap();
        assert_eq!(
            store.get(&key).unwrap().as_deref(),
            Some("signed-out registration")
        );
        store.delete(&key).unwrap();
        assert_eq!(store.get(&key).unwrap(), None);
    }

    #[test]
    fn unavailable_legacy_cleanup_cannot_keep_or_restore_a_deleted_session() {
        struct UndeletableLegacy;

        impl SecretStore for UndeletableLegacy {
            fn get(&self, _: &SecretKey) -> Result<Option<String>, ConfigError> {
                Ok(Some("old session".into()))
            }

            fn set(&self, _: &SecretKey, _: &str) -> Result<(), ConfigError> {
                unreachable!("legacy storage should not receive new credentials")
            }

            fn delete(&self, _: &SecretKey) -> Result<(), ConfigError> {
                Err(ConfigError::Keychain("test cleanup failure".into()))
            }
        }

        let directory = tempfile::tempdir().unwrap();
        let store = WindowsProtectedSecretStore {
            directory: directory.path().to_owned(),
            legacy: Box::new(UndeletableLegacy),
        };
        let key = SecretKey {
            profile_id: "test".into(),
            host: "ai:openai".into(),
            username: uuid::Uuid::new_v4().to_string(),
        };

        assert_eq!(store.get(&key).unwrap().as_deref(), Some("old session"));
        // Start from a committed migration whose legacy cleanup failed. Test
        // the fallback and deletion independently of Windows file creation.
        let account = key.account();
        let directory = store.path(&account);
        fs::create_dir(&directory).unwrap();
        let record = directory.join(RECORD);
        assert_eq!(store.get(&key).unwrap(), None);
        let ciphertext = dpapi(b"new session", account.as_bytes(), true).unwrap();
        fs::write(&record, ciphertext.as_slice()).unwrap();
        assert_eq!(store.get(&key).unwrap().as_deref(), Some("new session"));
        assert!(store.delete(&key).is_err());
        assert!(!record.exists());
        assert_eq!(store.get(&key).unwrap(), None);
    }
}
