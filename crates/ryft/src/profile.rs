use std::path::{Path, PathBuf};

use gpui_kit::App;
use ryft_config::{ConfigError, Profile, SecretKey};
use ryft_git::{ExecContext, Identity, RepoSnapshot, SigningTools};

use crate::{
    git_helpers::{
        AskpassServer, AskpassSessionHandle, SessionContext, account_origin, url_origin,
    },
    github::{self, GitHubTokens},
    signing,
    workspace::AppServices,
};

pub fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

pub fn ssh_command(key_path: &Path) -> String {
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

/// Builds the per-command environment for the active profile. `remote_urls`
/// are the URLs the operation may contact, empty for local operations: its
/// askpass session holds the tokens of only those HTTPS origins, and the
/// profile's SSH key passphrase only when one of them is reached over SSH,
/// since every process git starts can ask the session. Runs on a background
/// thread because reading the keychain may block.
pub fn exec_context(
    profile: &Profile,
    remote_urls: &[String],
    tokens: &GitHubTokens,
    tools: &SigningTools,
    askpass: Option<&AskpassServer>,
    interactive: bool,
) -> Result<(ExecContext, Option<AskpassSessionHandle>), ConfigError> {
    let mut context = ExecContext {
        identity: profile_identity(profile),
        ..ExecContext::default()
    };
    context
        .config_overrides
        .extend(signing::signing_overrides(profile, tools));
    if let Some(key_path) = &profile.ssh_key_path {
        context
            .env
            .push(("GIT_SSH_COMMAND".into(), ssh_command(key_path)));
    }
    let origins: Vec<String> = remote_urls
        .iter()
        .filter_map(|url| url_origin(url))
        .collect();
    let mut answers = Vec::new();
    for account in &profile.https_accounts {
        context.config_overrides.push((
            format!("credential.https://{}.username", account.host),
            account.username.clone(),
        ));
        let Some(origin) = account_origin(&account.host).filter(|origin| origins.contains(origin))
        else {
            continue;
        };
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
                answers.push((origin, account.username.clone(), token));
            }
            Ok(None) => {}
            Err(error) => tracing::warn!("couldn't read the token for {}: {error}", account.host),
        }
    }
    // The profile's SSH keys, whose passphrases the keychain may remember:
    // the signing key, and the authentication key when SSH is used.
    let mut rememberable_keys: Vec<String> = Vec::new();
    let signing_key = profile
        .signing
        .as_ref()
        .and_then(signing::ssh_private_key_path);
    let authentication_key = profile
        .ssh_key_path
        .clone()
        .filter(|_| remote_urls.iter().any(|url| is_ssh_url(url)));
    for path in authentication_key.into_iter().chain(signing_key) {
        let path = path.display().to_string();
        if !rememberable_keys.contains(&path) {
            rememberable_keys.push(path);
        }
    }
    let mut passphrases = Vec::new();
    for path in &rememberable_keys {
        match tokens
            .secrets()
            .get(&signing::passphrase_key(&profile.id, path))
        {
            Ok(Some(passphrase)) => passphrases.push((path.clone(), passphrase)),
            Ok(None) => {}
            Err(error) => tracing::warn!("couldn't read the passphrase of {path}: {error}"),
        }
    }
    let session = askpass.map(|server| {
        let handle = server.register(SessionContext {
            profile_id: profile.id.clone(),
            profile_name: profile.name.clone(),
            accounts: profile
                .https_accounts
                .iter()
                .filter_map(|account| {
                    Some((account_origin(&account.host)?, account.username.clone()))
                })
                .collect(),
            tokens: answers,
            passphrases,
            rememberable_keys,
            interactive,
            github_api: Some(tokens.endpoints().clone()),
        });
        context.env.extend(server.env(&handle));
        handle
    });
    Ok((context, session))
}

/// Whether git reaches `url` over SSH: `ssh://` or scp-style `host:path`.
fn is_ssh_url(url: &str) -> bool {
    let url = url.trim();
    match url.split_once("://") {
        Some((scheme, _)) => matches!(
            scheme.to_lowercase().as_str(),
            "ssh" | "git+ssh" | "ssh+git"
        ),
        // A Windows drive (`C:\…`) or a local path isn't a host.
        None => url
            .split_once(':')
            .is_some_and(|(host, _)| host.len() > 1 && !host.contains(['/', '\\'])),
    }
}

/// The `.git/config` entries "Apply to Repository" writes so that commits made
/// outside Ryft use the profile's identity, signing and SSH key.
pub fn repository_config(profile: &Profile, tools: &SigningTools) -> Vec<(String, String)> {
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
    // The entries Ryft signs with (none without a key), except
    // `tag.gpgSign`: outside Ryft the repository keeps the user's own tag
    // signing.
    pairs.extend(
        signing::signing_overrides(profile, tools)
            .into_iter()
            .filter(|(key, _)| key != "tag.gpgSign"),
    );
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
pub fn detect_ssh_keys(ssh_directory: &Path) -> Vec<PathBuf> {
    const PREFERRED: [&str; 3] = ["id_ed25519", "id_ecdsa", "id_rsa"];
    let Ok(entries) = std::fs::read_dir(ssh_directory) else {
        return Vec::new();
    };
    let mut keys: Vec<PathBuf> = entries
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
pub fn detect_home_ssh_keys() -> Vec<PathBuf> {
    std::env::home_dir()
        .map(|home| detect_ssh_keys(&home.join(".ssh")))
        .unwrap_or_default()
}

pub fn find_profile(id: &str, cx: &App) -> Option<Profile> {
    AppServices::global(cx).profiles.find(id).cloned()
}

/// Applies `change` to the profile and persists it only when something changed.
pub fn update_profile(id: &str, cx: &mut App, change: impl FnOnce(&mut Profile)) {
    let Some(mut profile) = find_profile(id, cx) else {
        return;
    };
    let before = profile.clone();
    change(&mut profile);
    if profile == before {
        return;
    }
    AppServices::update_profiles(cx, |profiles, _| {
        if let Some(stored) = profiles.find_mut(&profile.id) {
            *stored = profile;
        }
    });
}

#[cfg(test)]
mod tests {
    use std::{path::PathBuf, sync::Arc};

    use ryft_config::{HttpsAccount, MemorySecretStore, SecretStore, SigningConfig, SigningFormat};
    use ryft_git::SigningTool;
    use ryft_github::Endpoints;

    use super::*;

    fn tokens(secrets: Arc<MemorySecretStore>) -> GitHubTokens {
        GitHubTokens::new(secrets, Endpoints::default(), None)
    }

    fn context_of(profile: &Profile, tools: &SigningTools) -> ExecContext {
        exec_context(profile, &[], &tokens(Arc::default()), tools, None, true)
            .unwrap()
            .0
    }

    fn signing_profile(key: &str, sign_commits: bool) -> Profile {
        Profile {
            signing: Some(SigningConfig {
                format: SigningFormat::Ssh,
                key: key.into(),
                sign_commits,
                sign_tags: true,
            }),
            ..Profile::default()
        }
    }

    #[test]
    fn signing_overrides_follow_the_profile() {
        let tools = SigningTools::default();
        let off = context_of(&signing_profile("/k/id_ed25519.pub", false), &tools);
        assert_eq!(
            off.config_overrides,
            vec![
                ("user.signingkey".into(), "/k/id_ed25519.pub".into()),
                ("gpg.format".into(), "ssh".into()),
                ("commit.gpgsign".into(), "false".into()),
                ("tag.gpgSign".into(), "false".into()),
            ]
        );
        let without_key = context_of(&signing_profile("  ", true), &tools);
        assert!(without_key.config_overrides.is_empty());
        let home = std::env::home_dir().unwrap();
        let expanded = context_of(&signing_profile("~/.ssh/id_ed25519.pub", true), &tools);
        assert_eq!(
            expanded.config_overrides[0],
            (
                "user.signingkey".to_string(),
                home.join(".ssh/id_ed25519.pub").display().to_string()
            )
        );
    }

    #[test]
    fn signing_programs_are_passed_only_when_git_wouldnt_find_them() {
        let profile = signing_profile("/k/id_ed25519.pub", true);
        let detected = SigningTools {
            ssh_keygen: Some(SigningTool {
                path: PathBuf::from("/opt/ssh/ssh-keygen"),
                from_git_config: false,
            }),
            ..SigningTools::default()
        };
        assert!(
            context_of(&profile, &detected)
                .config_overrides
                .contains(&("gpg.ssh.program".into(), "/opt/ssh/ssh-keygen".into()))
        );
        let configured = SigningTools {
            ssh_keygen: Some(SigningTool {
                path: PathBuf::from("/opt/ssh/ssh-keygen"),
                from_git_config: true,
            }),
            ..SigningTools::default()
        };
        assert!(
            !context_of(&profile, &configured)
                .config_overrides
                .iter()
                .any(|(key, _)| key == "gpg.ssh.program")
        );
        assert!(
            !repository_config(&profile, &detected)
                .iter()
                .any(|(key, _)| key == "tag.gpgSign")
        );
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
                sign_tags: true,
            }),
            ..Profile::default()
        };
        let (context, _) = exec_context(
            &profile,
            &[],
            &tokens(Arc::default()),
            &SigningTools::default(),
            None,
            true,
        )
        .unwrap();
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
        let (context, session) = exec_context(
            &profile,
            &[],
            &tokens(Arc::default()),
            &SigningTools::default(),
            None,
            true,
        )
        .unwrap();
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
        let (context, _) = exec_context(
            &profile,
            &[],
            &tokens(secrets.clone()),
            &SigningTools::default(),
            None,
            true,
        )
        .unwrap();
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
        let (context, session) = exec_context(
            &profile,
            &["https://github.com/acme/app.git".to_string()],
            &tokens(secrets.clone()),
            &SigningTools::default(),
            Some(&server),
            true,
        )
        .unwrap();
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

        // A local operation, or one reaching github.com over plain HTTP or
        // another port, doesn't get the token.
        for remote_urls in [
            Vec::new(),
            vec!["http://github.com/acme/app.git".to_string()],
            vec!["https://github.com:8443/acme/app.git".to_string()],
        ] {
            let (context, _) = exec_context(
                &profile,
                &remote_urls,
                &tokens(secrets.clone()),
                &SigningTools::default(),
                None,
                true,
            )
            .unwrap();
            assert!(
                !context
                    .config_overrides
                    .contains(&("credential.https://github.com.helper".into(), String::new())),
                "{remote_urls:?}"
            );
        }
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
