use ryft_config::{ConfigError, Profile, SecretKey};
use ryft_git::{ExecContext, Identity, RepoSnapshot};

use crate::{
    git_helpers::{AskpassServer, AskpassSessionHandle, SessionContext},
    github::{self, GitHubTokens},
};

pub fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

pub fn ssh_command(key_path: &std::path::Path) -> String {
    format!(
        "ssh -i {} -o IdentitiesOnly=yes",
        shell_quote(&key_path.display().to_string())
    )
}

pub fn profile_identity(profile: &Profile) -> Option<Identity> {
    profile.has_identity().then(|| Identity {
        name: profile.author_name.trim().to_string(),
        email: profile.author_email.trim().to_string(),
    })
}

/// Builds the per-command environment for the active profile. Runs on a
/// background thread because reading the keychain may block.
pub fn exec_context(
    profile: &Profile,
    remote_url: Option<&str>,
    tokens: &GitHubTokens,
    askpass: Option<&AskpassServer>,
    interactive: bool,
) -> Result<(ExecContext, Option<AskpassSessionHandle>), ConfigError> {
    let mut context = ExecContext {
        identity: profile_identity(profile),
        ..ExecContext::default()
    };
    if let Some(signing) = profile
        .signing
        .as_ref()
        .filter(|signing| signing.sign_commits)
    {
        context
            .config_overrides
            .push(("user.signingkey".into(), signing.key.clone()));
        context
            .config_overrides
            .push(("gpg.format".into(), signing.format.git_value().into()));
        context
            .config_overrides
            .push(("commit.gpgsign".into(), "true".into()));
    }
    if let Some(key_path) = &profile.ssh_key_path {
        context
            .env
            .push(("GIT_SSH_COMMAND".into(), ssh_command(key_path)));
    }
    let mut answers = Vec::new();
    for account in &profile.https_accounts {
        context.config_overrides.push((
            format!("credential.https://{}.username", account.host),
            account.username.clone(),
        ));
        let key = SecretKey {
            profile_id: profile.id.clone(),
            host: account.host.clone(),
            username: account.username.clone(),
        };
        let token = match &profile.github {
            Some(github) if account.host == github::HOST && account.username == github.login => {
                tokens
                    .token(&profile.id, github)
                    .map_err(|error| error.to_string())
            }
            _ => tokens
                .secrets()
                .get(&key)
                .map_err(|error| error.to_string()),
        };
        // An empty helper value clears every earlier helper for this host, so
        // the profile's token wins over osxkeychain/store entries of another
        // identity.
        match token {
            Ok(Some(token)) => {
                context.config_overrides.push((
                    format!("credential.https://{}.helper", account.host),
                    String::new(),
                ));
                answers.push((account.host.clone(), account.username.clone(), token));
            }
            Ok(None) => {}
            Err(error) => tracing::warn!("couldn't read the token for {}: {error}", account.host),
        }
    }
    let session = askpass.map(|server| {
        let handle = server.register(SessionContext {
            profile_id: profile.id.clone(),
            profile_name: profile.name.clone(),
            remote_url: remote_url.map(str::to_string),
            accounts: profile
                .https_accounts
                .iter()
                .map(|account| (account.host.clone(), account.username.clone()))
                .collect(),
            tokens: answers,
            interactive,
        });
        context.env.extend(server.env(&handle));
        handle
    });
    Ok((context, session))
}

/// The `.git/config` entries "Apply to Repository" writes so that commits made
/// outside Ryft use the profile's identity, signing and SSH key.
pub fn repository_config(profile: &Profile) -> Vec<(String, String)> {
    let mut pairs = vec![
        (
            "user.name".to_string(),
            profile.author_name.trim().to_string(),
        ),
        (
            "user.email".to_string(),
            profile.author_email.trim().to_string(),
        ),
    ];
    if let Some(signing) = &profile.signing {
        pairs.push(("user.signingkey".into(), signing.key.clone()));
        pairs.push(("gpg.format".into(), signing.format.git_value().into()));
        pairs.push((
            "commit.gpgsign".into(),
            if signing.sign_commits {
                "true"
            } else {
                "false"
            }
            .into(),
        ));
    }
    if let Some(key_path) = &profile.ssh_key_path {
        pairs.push(("core.sshCommand".into(), ssh_command(key_path)));
    }
    pairs
}

/// True when the profile has an identity and the repository would commit
/// under a different one outside Ryft.
pub fn identity_mismatch(snapshot: &RepoSnapshot, profile: &Profile) -> bool {
    match profile_identity(profile) {
        Some(identity) => snapshot.identity.as_ref() != Some(&identity),
        None => false,
    }
}

/// Private keys in `ssh_directory` that have a matching `.pub` file, with the
/// conventional names first.
pub fn detect_ssh_keys(ssh_directory: &std::path::Path) -> Vec<std::path::PathBuf> {
    const PREFERRED: [&str; 3] = ["id_ed25519", "id_ecdsa", "id_rsa"];
    let Ok(entries) = std::fs::read_dir(ssh_directory) else {
        return Vec::new();
    };
    let mut keys: Vec<std::path::PathBuf> = entries
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| {
            let public = entry.path();
            let private = public.with_extension("");
            (public
                .extension()
                .is_some_and(|extension| extension == "pub")
                && private.is_file())
            .then_some(private)
        })
        .collect();
    keys.sort_by_cached_key(|path| {
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let rank = PREFERRED
            .iter()
            .position(|preferred| *preferred == name)
            .unwrap_or(PREFERRED.len());
        (rank, name)
    });
    keys
}

/// `detect_ssh_keys` on `~/.ssh`.
pub fn detect_home_ssh_keys() -> Vec<std::path::PathBuf> {
    std::env::var_os("HOME")
        .map(|home| detect_ssh_keys(&std::path::Path::new(&home).join(".ssh")))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use std::{path::PathBuf, sync::Arc};

    use ryft_config::{HttpsAccount, MemorySecretStore, SecretStore, SigningConfig, SigningFormat};
    use ryft_github::Endpoints;

    use super::*;

    fn tokens(secrets: Arc<MemorySecretStore>) -> GitHubTokens {
        GitHubTokens::new(secrets, Endpoints::default(), None)
    }

    #[test]
    fn exec_context_carries_identity_signing_and_ssh_key() {
        let profile = Profile {
            name: "Work".into(),
            author_name: "Ada".into(),
            author_email: "ada@work.example".into(),
            ssh_key_path: Some(PathBuf::from("/Users/ada/.ssh/it's_work")),
            signing: Some(SigningConfig {
                format: SigningFormat::Ssh,
                key: "/Users/ada/.ssh/work.pub".into(),
                sign_commits: true,
            }),
            ..Profile::default()
        };
        let (context, _) =
            exec_context(&profile, None, &tokens(Arc::default()), None, true).unwrap();
        assert_eq!(
            context.identity,
            Some(Identity {
                name: "Ada".into(),
                email: "ada@work.example".into()
            })
        );
        assert!(
            context
                .config_overrides
                .contains(&("gpg.format".into(), "ssh".into()))
        );
        assert!(
            context
                .config_overrides
                .contains(&("commit.gpgsign".into(), "true".into()))
        );
        assert_eq!(
            context.env,
            vec![(
                "GIT_SSH_COMMAND".into(),
                "ssh -i '/Users/ada/.ssh/it'\\''s_work' -o IdentitiesOnly=yes".into()
            )]
        );
    }

    #[test]
    fn empty_identity_is_not_forced() {
        let profile = Profile::default();
        let (context, session) =
            exec_context(&profile, None, &tokens(Arc::default()), None, true).unwrap();
        assert!(context.identity.is_none());
        assert!(context.config_overrides.is_empty());
        assert!(session.is_none());
    }

    #[test]
    fn stored_tokens_bypass_other_helpers_and_join_the_askpass_session() {
        let profile = Profile {
            id: "work".into(),
            https_accounts: vec![HttpsAccount {
                host: "github.com".into(),
                username: "ada".into(),
            }],
            ..Profile::default()
        };
        let secrets = Arc::new(MemorySecretStore::default());
        let (context, _) =
            exec_context(&profile, None, &tokens(secrets.clone()), None, true).unwrap();
        assert_eq!(
            context.config_overrides,
            vec![(
                "credential.https://github.com.username".into(),
                "ada".into()
            )]
        );

        secrets
            .set(
                &SecretKey {
                    profile_id: "work".into(),
                    host: "github.com".into(),
                    username: "ada".into(),
                },
                "token",
            )
            .unwrap();
        let (server, _prompts) = AskpassServer::start(PathBuf::from("/usr/bin/false")).unwrap();
        let (context, session) =
            exec_context(&profile, None, &tokens(secrets), Some(&server), true).unwrap();
        assert!(
            context
                .config_overrides
                .contains(&("credential.https://github.com.helper".into(), String::new()))
        );
        let session = session.unwrap();
        assert!(
            context
                .env
                .iter()
                .any(|(key, value)| key == "GIT_ASKPASS" && value == "/usr/bin/false")
        );
        assert!(session.take_pending_tokens().is_empty());
    }

    #[test]
    fn detect_ssh_keys_lists_key_pairs_with_conventional_names_first() {
        let directory = tempfile::tempdir().unwrap();
        for name in [
            "id_rsa",
            "id_rsa.pub",
            "id_ed25519",
            "id_ed25519.pub",
            "orphan.pub",
            "config",
        ] {
            std::fs::write(directory.path().join(name), "").unwrap();
        }
        assert_eq!(
            detect_ssh_keys(directory.path()),
            vec![
                directory.path().join("id_ed25519"),
                directory.path().join("id_rsa")
            ]
        );
        assert!(detect_ssh_keys(&directory.path().join("absent")).is_empty());
    }
}
