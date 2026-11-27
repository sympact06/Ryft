//! Commit signing: the git configuration a profile signs with, the
//! allowed-signers file git checks SSH signatures against, and the rules
//! that turn git's and GitHub's verdicts into a badge.

use std::{
    fs,
    hash::{DefaultHasher, Hash as _, Hasher as _},
    io,
    path::{Path, PathBuf},
    sync::Arc,
};

use gpui_kit::{App, Hsla, SharedString, assets::IconName, component::ActiveTheme as _};
use ryft_config::{Profile, SecretKey, SecretStore, SigningConfig, SigningFormat};
use ryft_git::{
    CommitSignature, ExecContext, GitError, SignatureCheck, SignatureFormat, SigningTool,
    SigningTools, SshPublicKey, allowed_signers_line,
};
use ryft_github::CommitVerification;

use crate::{ResultExt as _, git_helpers::AskpassSessionHandle};

/// The keychain host under which SSH key passphrases are remembered.
pub const PASSPHRASE_HOST: &str = "ssh-passphrase";

const ALLOWED_SIGNERS_FILE: &str = "allowed_signers";

pub fn passphrase_key(profile_id: &str, private_key: &str) -> SecretKey {
    SecretKey {
        profile_id: profile_id.to_string(),
        host: PASSPHRASE_HOST.to_string(),
        username: private_key.to_string(),
    }
}

/// `text` with a leading `~/` (or `~\`) replaced by the home directory.
pub fn expand_home(text: &str) -> PathBuf {
    let text = text.trim();
    if let Some(rest) = text.strip_prefix("~/").or_else(|| text.strip_prefix("~\\"))
        && let Some(home) = std::env::home_dir()
    {
        return home.join(rest);
    }
    PathBuf::from(text)
}

/// Whether `key` is an SSH key itself rather than the path of one, as git
/// tells them apart.
pub fn is_literal_ssh_key(key: &str) -> bool {
    let key = key.trim();
    ["key::", "ssh-", "ecdsa-", "sk-"]
        .iter()
        .any(|prefix| key.starts_with(prefix))
}

fn ssh_key_file(signing: &SigningConfig) -> Option<PathBuf> {
    (signing.format == SigningFormat::Ssh && signing.has_key() && !is_literal_ssh_key(&signing.key))
        .then(|| expand_home(&signing.key))
}

/// The `.pub` file of an SSH signing key configured by path.
pub fn ssh_public_key_path(signing: &SigningConfig) -> Option<PathBuf> {
    let path = ssh_key_file(signing)?;
    if path.as_os_str().to_string_lossy().ends_with(".pub") {
        return Some(path);
    }
    let mut public = path.into_os_string();
    public.push(".pub");
    Some(PathBuf::from(public))
}

/// The private key file of an SSH signing key configured by path.
pub fn ssh_private_key_path(signing: &SigningConfig) -> Option<PathBuf> {
    let path = ssh_key_file(signing)?;
    let text = path.as_os_str().to_string_lossy();
    match text.strip_suffix(".pub") {
        Some(private) => Some(PathBuf::from(private)),
        None => Some(path),
    }
}

/// The public key of an SSH signing key, from its file or the literal key.
pub fn ssh_public_key(signing: &SigningConfig) -> Option<SshPublicKey> {
    if signing.format != SigningFormat::Ssh {
        return None;
    }
    if is_literal_ssh_key(&signing.key) {
        let key = signing.key.trim();
        return SshPublicKey::parse(key.strip_prefix("key::").unwrap_or(key));
    }
    SshPublicKey::read(&ssh_public_key_path(signing)?).ok()
}

/// The program override for `format`, when git wouldn't find the tool from
/// its own configuration.
fn tool_override(format: SigningFormat, tools: &SigningTools) -> Option<(String, String)> {
    let (key, tool) = match format {
        SigningFormat::Ssh => ("gpg.ssh.program", tools.ssh_keygen.as_ref()),
        SigningFormat::OpenPgp => ("gpg.program", tools.gpg.as_ref()),
    };
    tool.filter(|tool| !tool.from_git_config)
        .map(|tool| (key.to_string(), tool.path.display().to_string()))
}

/// The `-c` overrides that make git sign as `profile`. Empty when the profile
/// doesn't sign, so git follows its own configuration.
pub fn signing_overrides(profile: &Profile, tools: &SigningTools) -> Vec<(String, String)> {
    let Some(signing) = profile.signing.as_ref().filter(|signing| signing.has_key()) else {
        return Vec::new();
    };
    let key = match ssh_key_file(signing) {
        Some(path) => path.display().to_string(),
        None => signing.key.trim().to_string(),
    };
    let mut overrides = vec![
        ("user.signingkey".to_string(), key),
        (
            "gpg.format".to_string(),
            signing.format.git_value().to_string(),
        ),
        (
            "commit.gpgsign".to_string(),
            signing.sign_commits.to_string(),
        ),
        // Ryft passes `-s` itself; a global `tag.gpgSign` would make git
        // open an editor for lightweight tags.
        ("tag.gpgSign".to_string(), "false".to_string()),
    ];
    overrides.extend(tool_override(signing.format, tools));
    overrides
}

/// The configuration git verifies signatures with. Ryft checks the selected
/// commit on its own, so a repository's `.git/config` must not choose the
/// program that runs or the SSH keys that count as trusted: every signing
/// program and the allowed-signers file are passed on the command line,
/// which overrides the repository. The allowed-signers file is the global
/// one, else one Ryft writes listing every profile's SSH signing key under
/// its email. Writes that file, so run it off the UI thread.
pub fn verification_context(
    profiles: &[Profile],
    tools: &SigningTools,
    config_dir: &Path,
) -> ExecContext {
    let allowed_signers = match &tools.allowed_signers_file {
        Some(file) => file.clone(),
        None => {
            let contents: String = profiles
                .iter()
                .filter_map(|profile| {
                    let email = profile.author_email.trim();
                    let key = ssh_public_key(profile.signing.as_ref()?)?;
                    (!email.is_empty()).then(|| format!("{}\n", allowed_signers_line(email, &key)))
                })
                .collect();
            let path = config_dir.join(ALLOWED_SIGNERS_FILE);
            // Without the file, verification fails instead of falling back
            // to the repository's choice.
            write_if_changed(config_dir, &path, &contents).log_err();
            path.display().to_string()
        }
    };
    let program = |tool: &Option<SigningTool>, default: &str| {
        tool.as_ref().map_or_else(
            || default.to_string(),
            |tool| tool.path.display().to_string(),
        )
    };
    ExecContext {
        config_overrides: vec![
            ("gpg.ssh.allowedSignersFile".to_string(), allowed_signers),
            (
                "gpg.ssh.program".to_string(),
                program(&tools.ssh_keygen, "ssh-keygen"),
            ),
            ("gpg.program".to_string(), program(&tools.gpg, "gpg")),
            (
                "gpg.x509.program".to_string(),
                program(&tools.gpgsm, "gpgsm"),
            ),
        ],
        ..ExecContext::default()
    }
}

fn write_if_changed(directory: &Path, path: &Path, contents: &str) -> io::Result<()> {
    if fs::read_to_string(path).is_ok_and(|existing| existing == contents) {
        return Ok(());
    }
    fs::create_dir_all(directory)?;
    let temporary = directory.join(format!("{ALLOWED_SIGNERS_FILE}.tmp"));
    fs::write(&temporary, contents)?;
    fs::rename(&temporary, path)
}

/// Changes whenever something verification depends on changes: the
/// profiles' emails and signing keys, or the signing programs.
pub fn signing_digest(profiles: &[Profile], tools: &SigningTools) -> u64 {
    let mut hasher = DefaultHasher::new();
    for profile in profiles {
        profile.author_email.hash(&mut hasher);
        profile.signing.hash(&mut hasher);
    }
    let tool = |tool: &Option<SigningTool>| {
        tool.as_ref()
            .map(|tool| (tool.path.clone(), tool.from_git_config))
    };
    tool(&tools.ssh_keygen).hash(&mut hasher);
    tool(&tools.gpg).hash(&mut hasher);
    tool(&tools.gpgsm).hash(&mut hasher);
    tools.allowed_signers_file.hash(&mut hasher);
    hasher.finish()
}

/// Whether signing failed because ssh-keygen or gpg rejected a passphrase.
pub fn is_wrong_passphrase(error: &GitError) -> bool {
    match error {
        GitError::Command(command) => {
            let stderr = command.stderr.to_lowercase();
            stderr.contains("incorrect passphrase") || stderr.contains("bad passphrase")
        }
        _ => false,
    }
}

/// Forgets the remembered passphrases that `error` shows were wrong, so the
/// next attempt asks for them again.
pub fn forget_rejected_passphrases(
    error: &GitError,
    session: Option<&AskpassSessionHandle>,
    profile_id: &str,
    secrets: &dyn SecretStore,
) {
    let Some(session) = session.filter(|_| is_wrong_passphrase(error)) else {
        return;
    };
    for path in session.take_answered_saved_passphrases() {
        secrets.delete(&passphrase_key(profile_id, &path)).log_err();
    }
}

/// Git's local check of a commit's signature.
#[derive(Clone, Debug)]
pub enum SignatureState {
    Checking,
    /// `None` when git found no signature it could check.
    Checked(Option<Arc<CommitSignature>>),
    Failed(SharedString),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BadgeStatus {
    Verified,
    Unverified,
    Signed,
    Invalid,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignatureBadge {
    pub status: BadgeStatus,
    pub explanation: SharedString,
}

fn badge(status: BadgeStatus, explanation: impl Into<SharedString>) -> SignatureBadge {
    SignatureBadge {
        status,
        explanation: explanation.into(),
    }
}

/// The badge of a signed commit, from git's local check and GitHub's
/// verdict (`Some(None)`: GitHub doesn't have the commit). A bad signature
/// always wins; otherwise GitHub's verdict beats the local check.
pub fn signature_badge(
    local: Option<&SignatureState>,
    github: Option<&Option<CommitVerification>>,
) -> SignatureBadge {
    if let Some(SignatureState::Checked(Some(signature))) = local
        && signature.check == SignatureCheck::Bad
    {
        return badge(
            BadgeStatus::Invalid,
            "The signature doesn't match the commit's contents.",
        );
    }
    if let Some(Some(verification)) = github {
        return if verification.verified {
            badge(BadgeStatus::Verified, "GitHub verified this signature.")
        } else {
            badge(
                BadgeStatus::Unverified,
                github_reason_text(&verification.reason),
            )
        };
    }
    match local {
        Some(SignatureState::Checked(Some(signature))) => {
            let key = if signature.key.is_empty() {
                &signature.fingerprint
            } else {
                &signature.key
            };
            match signature.check {
                SignatureCheck::Good => badge(
                    BadgeStatus::Verified,
                    format!(
                        "Git checked the signature: good signature from {}.",
                        signature.signer
                    ),
                ),
                SignatureCheck::GoodUnknownValidity => badge(
                    BadgeStatus::Signed,
                    format!("Good signature from a key Git doesn't trust yet ({key})."),
                ),
                SignatureCheck::ExpiredSignature => {
                    badge(BadgeStatus::Unverified, "The signature has expired.")
                }
                SignatureCheck::ExpiredKey => badge(
                    BadgeStatus::Unverified,
                    "Signed with a key that has expired.",
                ),
                SignatureCheck::RevokedKey => {
                    badge(BadgeStatus::Unverified, "Signed with a revoked key.")
                }
                SignatureCheck::CannotCheck => badge(
                    BadgeStatus::Signed,
                    "Git can't check this signature because the public key isn't available here.",
                ),
                SignatureCheck::Unreadable | SignatureCheck::Bad => {
                    badge(BadgeStatus::Signed, "Git couldn't read this signature.")
                }
            }
        }
        Some(SignatureState::Checked(None)) => {
            badge(BadgeStatus::Signed, "Git found no signature it can check.")
        }
        Some(SignatureState::Failed(error)) => badge(
            BadgeStatus::Signed,
            format!("Couldn't check the signature: {error}"),
        ),
        Some(SignatureState::Checking) | None => badge(
            BadgeStatus::Signed,
            "Signed; the signature hasn't been checked yet.",
        ),
    }
}

/// Explains GitHub's `verification.reason`.
pub fn github_reason_text(reason: &str) -> SharedString {
    match reason {
        "valid" => "GitHub verified this signature.".into(),
        "unsigned" => "GitHub found no signature.".into(),
        "unknown_key" => "The key isn't added to any GitHub account.".into(),
        "unverified_email" => {
            "The commit email isn't verified on the signer's GitHub account.".into()
        }
        "bad_email" => "The commit email isn't one of the key's identities.".into(),
        "no_user" => "No GitHub account uses the commit email.".into(),
        "expired_key" => "The signing key has expired.".into(),
        "not_signing_key" => "The key isn't allowed to sign.".into(),
        "invalid" => "The signature doesn't match the commit.".into(),
        "malformed_signature" => "GitHub couldn't read the signature.".into(),
        "unknown_signature_type" => "GitHub doesn't support this kind of signature.".into(),
        "gpgverify_error" | "gpgverify_unavailable" => {
            "GitHub couldn't check the signature right now.".into()
        }
        "bad_cert" | "ocsp_pending" | "ocsp_error" | "ocsp_revoked" => {
            "GitHub couldn't validate the signing certificate.".into()
        }
        other => format!("GitHub didn't verify the signature ({other}).").into(),
    }
}

/// GitHub verdicts that the committer can fix in their profile's settings.
pub fn fixable_in_settings(reason: &str) -> bool {
    matches!(
        reason,
        "unknown_key" | "unverified_email" | "bad_email" | "no_user"
    )
}

pub fn badge_label(status: BadgeStatus) -> &'static str {
    match status {
        BadgeStatus::Verified => "Verified",
        BadgeStatus::Unverified => "Unverified",
        BadgeStatus::Signed => "Signed",
        BadgeStatus::Invalid => "Invalid signature",
    }
}

pub fn badge_icon(status: BadgeStatus) -> IconName {
    match status {
        BadgeStatus::Verified => IconName::ShieldCheck,
        BadgeStatus::Unverified => IconName::ShieldAlert,
        BadgeStatus::Signed => IconName::Shield,
        BadgeStatus::Invalid => IconName::ShieldX,
    }
}

pub fn badge_color(status: BadgeStatus, cx: &App) -> Hsla {
    let theme = cx.theme();
    match status {
        BadgeStatus::Verified => theme.success,
        BadgeStatus::Unverified => theme.warning,
        BadgeStatus::Signed => theme.muted_foreground,
        BadgeStatus::Invalid => theme.danger,
    }
}

pub fn format_label(format: SignatureFormat) -> &'static str {
    match format {
        SignatureFormat::Ssh => "SSH",
        SignatureFormat::OpenPgp => "OpenPGP",
        SignatureFormat::X509 => "X.509",
        SignatureFormat::Unknown => "Unknown format",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn signature(check: SignatureCheck) -> SignatureState {
        SignatureState::Checked(Some(Arc::new(CommitSignature {
            format: SignatureFormat::Ssh,
            check,
            signer: "ada@example.com".into(),
            key: "SHA256:abc".into(),
            fingerprint: "SHA256:abc".into(),
            primary_fingerprint: String::new(),
            output: String::new(),
        })))
    }

    fn verdict(verified: bool, reason: &str) -> Option<CommitVerification> {
        Some(CommitVerification {
            verified,
            reason: reason.into(),
        })
    }

    #[test]
    fn a_bad_local_signature_beats_githubs_verdict() {
        let badge = signature_badge(
            Some(&signature(SignatureCheck::Bad)),
            Some(&verdict(true, "valid")),
        );
        assert_eq!(badge.status, BadgeStatus::Invalid);
    }

    #[test]
    fn githubs_verdict_beats_a_good_local_check() {
        let badge = signature_badge(
            Some(&signature(SignatureCheck::Good)),
            Some(&verdict(false, "unknown_key")),
        );
        assert_eq!(badge.status, BadgeStatus::Unverified);
        assert_eq!(
            badge.explanation,
            "The key isn't added to any GitHub account."
        );
        let verified = signature_badge(None, Some(&verdict(true, "valid")));
        assert_eq!(verified.status, BadgeStatus::Verified);
    }

    #[test]
    fn local_checks_decide_without_github() {
        let good = signature_badge(Some(&signature(SignatureCheck::Good)), Some(&None));
        assert_eq!(good.status, BadgeStatus::Verified);
        assert!(good.explanation.contains("ada@example.com"));
        let untrusted =
            signature_badge(Some(&signature(SignatureCheck::GoodUnknownValidity)), None);
        assert_eq!(untrusted.status, BadgeStatus::Signed);
        assert!(untrusted.explanation.contains("SHA256:abc"));
        let revoked = signature_badge(Some(&signature(SignatureCheck::RevokedKey)), None);
        assert_eq!(revoked.status, BadgeStatus::Unverified);
        assert_eq!(signature_badge(None, None).status, BadgeStatus::Signed);
    }

    #[test]
    fn ssh_key_paths_are_derived_from_either_file() {
        let signing = |key: &str| SigningConfig {
            format: SigningFormat::Ssh,
            key: key.into(),
            sign_commits: true,
            sign_tags: true,
        };
        assert_eq!(
            ssh_public_key_path(&signing("/k/id_ed25519")),
            Some(PathBuf::from("/k/id_ed25519.pub"))
        );
        assert_eq!(
            ssh_private_key_path(&signing("/k/id_ed25519.pub")),
            Some(PathBuf::from("/k/id_ed25519"))
        );
        assert_eq!(ssh_public_key_path(&signing("ssh-ed25519 AAAA")), None);
        assert_eq!(ssh_private_key_path(&signing("")), None);
        let home = std::env::home_dir().unwrap();
        assert_eq!(expand_home("~/.ssh/key.pub"), home.join(".ssh/key.pub"));
    }

    #[test]
    fn allowed_signers_list_profiles_with_ssh_keys() {
        let directory = tempfile::tempdir().unwrap();
        let profile = Profile {
            author_email: "ada@example.com".into(),
            signing: Some(SigningConfig {
                format: SigningFormat::Ssh,
                key: "key::ssh-ed25519 AAAAkey".into(),
                sign_commits: true,
                sign_tags: true,
            }),
            ..Profile::default()
        };
        let context = verification_context(
            &[profile, Profile::default()],
            &SigningTools::default(),
            directory.path(),
        );
        let path = directory.path().join(ALLOWED_SIGNERS_FILE);
        assert_eq!(
            context.config_overrides[0],
            (
                "gpg.ssh.allowedSignersFile".to_string(),
                path.display().to_string()
            )
        );
        assert_eq!(
            fs::read_to_string(path).unwrap(),
            "ada@example.com namespaces=\"git\" ssh-ed25519 AAAAkey\n"
        );
    }

    /// Ryft verifies the selected commit by itself, so a cloned repository
    /// must not pick the program that runs or the keys it trusts.
    #[cfg(unix)]
    #[test]
    fn repository_config_cant_choose_the_verifier_or_trusted_keys() {
        use std::os::unix::fs::PermissionsExt as _;

        use ryft_git::{RunOptions, SigningTool, test_support::TestRepo};

        let repo = TestRepo::new().unwrap();
        let ssh_keygen = SigningTools::detect(&repo.git)
            .ssh_keygen
            .expect("ssh-keygen is installed")
            .path;
        let key = repo.home().join("key");
        ryft_git::generate_ssh_key(&ssh_keygen, &key, "test@ryft.dev", None).unwrap();
        let public_key = repo.home().join("key.pub");
        let mut signing = repo.context();
        signing.config_overrides.extend([
            ("gpg.format".to_string(), "ssh".to_string()),
            (
                "user.signingkey".to_string(),
                public_key.display().to_string(),
            ),
            (
                "gpg.ssh.program".to_string(),
                ssh_keygen.display().to_string(),
            ),
        ]);
        repo.git
            .run(
                repo.workdir(),
                &["commit", "-q", "-S", "--allow-empty", "-m", "Signed"].map(std::ffi::OsStr::new),
                &signing,
                RunOptions::default(),
            )
            .unwrap();

        let marker = repo.home().join("verifier-ran");
        let script = repo.home().join("verifier.sh");
        fs::write(
            &script,
            format!("#!/bin/sh\ntouch '{}'\nexit 1\n", marker.display()),
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        let trusted = repo.home().join("trusted");
        fs::write(
            &trusted,
            allowed_signers_line(
                "maintainer@example.com",
                &SshPublicKey::read(&public_key).unwrap(),
            ),
        )
        .unwrap();
        for (key, value) in [
            ("gpg.ssh.program", &script),
            ("gpg.program", &script),
            ("gpg.ssh.allowedSignersFile", &trusted),
        ] {
            repo.git(&["config", key, &value.display().to_string()])
                .unwrap();
        }

        let tools = SigningTools {
            ssh_keygen: Some(SigningTool {
                path: ssh_keygen,
                from_git_config: false,
            }),
            ..SigningTools::default()
        };
        let config_dir = tempfile::tempdir().unwrap();
        let mut verify = repo.context();
        verify
            .config_overrides
            .extend(verification_context(&[], &tools, config_dir.path()).config_overrides);
        let signature =
            ryft_git::verify_commit(&repo.git, repo.workdir(), repo.head().unwrap(), &verify)
                .unwrap()
                .expect("the commit is signed");
        assert!(!marker.exists(), "the repository's verifier ran");
        assert_eq!(signature.check, SignatureCheck::GoodUnknownValidity);
        assert_ne!(signature.signer, "maintainer@example.com");
    }
}
