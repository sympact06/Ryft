use std::{
    fs::{self, File, OpenOptions, TryLockError},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use ryft_ai::{
    AiError, Client, ErrorCategory,
    chatgpt::{self, Account},
};
use ryft_config::{SecretKey, SecretStore};
use uuid::Uuid;

#[derive(Clone)]
pub(crate) struct Sessions {
    directory: PathBuf,
    store: Arc<dyn SecretStore>,
    client: Client,
}

impl Sessions {
    pub(crate) fn new(directory: &Path, store: Arc<dyn SecretStore>, client: Client) -> Self {
        Self {
            directory: directory.join("chatgpt-sessions"),
            store,
            client,
        }
    }

    pub(crate) fn lock(
        &self,
        profile: &str,
        registration: &str,
        cancelled: &AtomicBool,
    ) -> Result<Session<'_>, AiError> {
        let uuid = Uuid::parse_str(registration).map_err(|_| ErrorCategory::InvalidResponse)?;
        let registration = uuid.hyphenated().to_string();
        fs::create_dir_all(&self.directory).map_err(|_| ErrorCategory::Storage)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.directory.join(format!("{registration}.lock")))
            .map_err(|_| ErrorCategory::Storage)?;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if cancelled.load(Ordering::Acquire) {
                return Err(ErrorCategory::Cancelled.into());
            }
            match file.try_lock() {
                Ok(()) => break,
                Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(20));
                }
                Err(_) => return Err(ErrorCategory::Storage.into()),
            }
        }
        Ok(Session {
            _file: file,
            sessions: self,
            key: SecretKey {
                profile_id: profile.to_owned(),
                host: "ai:openai".into(),
                username: registration,
            },
        })
    }
}

pub(crate) struct Session<'a> {
    _file: File,
    sessions: &'a Sessions,
    key: SecretKey,
}

impl Session<'_> {
    pub(crate) fn read(&self) -> Result<Option<Account>, AiError> {
        self.sessions
            .store
            .get(&self.key)
            .map_err(|_| ErrorCategory::Storage)?
            .map(|record| serde_json::from_str(&record).map_err(|_| ErrorCategory::Storage.into()))
            .transpose()
    }

    pub(crate) fn write(&self, account: &Account) -> Result<(), AiError> {
        let record = serde_json::to_string(account).map_err(|_| ErrorCategory::InvalidResponse)?;
        self.sessions
            .store
            .set(&self.key, &record)
            .map_err(|_| ErrorCategory::Storage.into())
    }

    pub(crate) fn current(&self, cancelled: &AtomicBool) -> Result<Account, AiError> {
        let mut account = self.read()?.ok_or(ErrorCategory::Authentication)?;
        let was_signed_in = account.signed_in();
        let result = chatgpt::refresh_if_needed(&self.sessions.client, &mut account, cancelled);
        if matches!(result, Ok(true)) || (was_signed_in && !account.signed_in()) {
            self.write(&account)?;
        }
        result?;
        if cancelled.load(Ordering::Acquire) {
            return Err(ErrorCategory::Cancelled.into());
        }
        Ok(account)
    }

    /// Local removal is independent of the revocation result. A profile
    /// deletion also drops the retained client mapping.
    pub(crate) fn disconnect(&self, forget: bool) -> Result<bool, AiError> {
        if forget {
            let confirmed = match self.read() {
                Ok(Some(account)) => chatgpt::revoke(&self.sessions.client, &account).is_ok(),
                Ok(None) => true,
                Err(_) => false,
            };
            self.sessions
                .store
                .delete(&self.key)
                .map_err(|_| ErrorCategory::Storage)?;
            return Ok(confirmed);
        }

        let Some(mut account) = self.read()? else {
            return Ok(true);
        };
        let confirmed = chatgpt::revoke(&self.sessions.client, &account).is_ok();
        account.clear_session();
        self.write(&account)?;
        self.sessions
            .store
            .delete_legacy(&self.key)
            .map_err(|_| ErrorCategory::Storage)?;
        Ok(confirmed)
    }
}

#[cfg(test)]
mod tests {
    use ryft_config::MemorySecretStore;

    use super::*;

    #[test]
    fn forgetting_an_unreadable_session_removes_it_without_claiming_revocation() {
        let directory = tempfile::tempdir().unwrap();
        let store = Arc::new(MemorySecretStore::default());
        let sessions = Sessions::new(directory.path(), store.clone(), Client::default());
        let session = sessions
            .lock(
                "profile",
                &Uuid::new_v4().to_string(),
                &AtomicBool::new(false),
            )
            .unwrap();
        store.set(&session.key, "corrupt record").unwrap();

        assert!(!session.disconnect(true).unwrap());
        assert_eq!(store.get(&session.key).unwrap(), None);
    }

    #[test]
    fn registration_lock_never_waits_after_cancel_or_blocks_another_account() {
        let directory = tempfile::tempdir().unwrap();
        let store = Arc::new(MemorySecretStore::default());
        let first = Sessions::new(directory.path(), store.clone(), Client::default());
        let second = Sessions::new(directory.path(), store, Client::default());
        let cancelled = Arc::new(AtomicBool::new(false));
        let id = Uuid::new_v4().to_string();
        let other = Uuid::new_v4().to_string();
        let holder = first.lock("profile", &id, &cancelled).unwrap();
        second.lock("profile", &other, &cancelled).unwrap();
        let waiting = cancelled.clone();
        let expected = id.clone();
        let worker = thread::spawn(move || {
            second
                .lock("profile", &expected, &waiting)
                .err()
                .unwrap()
                .category
        });
        cancelled.store(true, Ordering::Release);
        assert_eq!(worker.join().unwrap(), ErrorCategory::Cancelled);
        drop(holder);
        assert!(first.lock("profile", &id, &AtomicBool::new(false)).is_ok());
    }
}
