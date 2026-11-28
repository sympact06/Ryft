//! Commit signing in the UI: signature badges in the commit details and the
//! graph, and the signing setup shared by Settings and the setup assistant.

use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    sync::Arc,
};

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    checkbox::Checkbox,
    h_flex,
    input::{Input, InputState},
    label::Label,
    notification::Notification,
    separator::Separator,
    spinner::Spinner,
    switch::Switch,
    tooltip::Tooltip,
    v_flex,
};
use gpui_kit::{
    AnyElement, App, AppContext as _, ClipboardItem, Context, Entity, InteractiveElement as _,
    IntoElement, ParentElement as _, PathPromptOptions, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Task, TestSupportExt as _, Window,
    div, prelude::FluentBuilder as _, px,
};
use ryft_config::{GitHubAccount, Profile, SigningConfig, SigningFormat, TokenSource};
use ryft_git::{
    CommitDetails, ConfiguredSigning, GitError, GpgSecretKey, InvalidGpgFormat, Oid,
    SignatureCheck, SignatureFormat, SigningTools, SshPublicKey,
};
use ryft_github::{CommitVerification, Email, GitHubError};

use ryft_telemetry::event::ErrorArea;

use crate::{
    ResultExt as _,
    dialogs::dialog_buttons,
    git_helpers::{PendingPassphrase, SessionContext},
    github::{self, Credentials, GitHubTokens},
    keyed_id,
    profile::{self, find_profile, update_profile},
    signing::{
        self, SignatureBadge, SignatureState, badge_color, badge_icon, badge_label,
        fixable_in_settings, format_label, github_reason_text, signature_badge,
    },
    ui,
    workspace::{AppServices, save_pending_passphrases, show_details, workdir_label},
};

/// The command that grants a GitHub CLI sign-in the signing-key scopes.
const GH_REFRESH_COMMAND: &str =
    "gh auth refresh -h github.com -s write:ssh_signing_key,write:gpg_key";

fn check_label(check: SignatureCheck) -> &'static str {
    match check {
        SignatureCheck::Good => "Good signature",
        SignatureCheck::GoodUnknownValidity => "Good signature from an untrusted key",
        SignatureCheck::Bad => "Bad signature",
        SignatureCheck::ExpiredSignature => "Expired signature",
        SignatureCheck::ExpiredKey => "Signed with an expired key",
        SignatureCheck::RevokedKey => "Signed with a revoked key",
        SignatureCheck::CannotCheck => "Can't check: the public key is missing",
        SignatureCheck::Unreadable => "Unreadable signature",
    }
}

/// Everything known about a signature, for the Details dialog.
fn signature_details_text(
    format: SignatureFormat,
    local: Option<&SignatureState>,
    github: Option<&Option<CommitVerification>>,
) -> String {
    let mut lines = vec![format!("Format: {}", format_label(format))];
    let mut output = None;
    lines.push(match local {
        None => "Git check: Not checked".to_string(),
        Some(SignatureState::Checking) => "Git check: Checking…".to_string(),
        Some(SignatureState::Failed(error)) => format!("Git check: Failed: {error}"),
        Some(SignatureState::Checked(None)) => "Git check: No signature found".to_string(),
        Some(SignatureState::Checked(Some(signature))) => {
            let mut check = format!("Git check: {}", check_label(signature.check));
            for (label, value) in [
                ("Signer", &signature.signer),
                ("Key", &signature.key),
                ("Fingerprint", &signature.fingerprint),
            ] {
                if !value.is_empty() {
                    check.push_str(&format!("\n{label}: {value}"));
                }
            }
            if !signature.output.is_empty() {
                output = Some(signature.output.clone());
            }
            check
        }
    });
    lines.push(match github {
        Some(Some(verification)) if verification.verified => "GitHub: Verified".to_string(),
        Some(Some(verification)) => format!(
            "GitHub: Not verified: {}",
            github_reason_text(&verification.reason)
        ),
        Some(None) => "GitHub: Not on GitHub".to_string(),
        None => "GitHub: Not checked".to_string(),
    });
    let mut text = lines.join("\n");
    if let Some(output) = output {
        text.push_str("\n\n");
        text.push_str(&output);
    }
    text
}

/// The signature row of the commit details: the badge, what it means, and
/// a way to fix verdicts the committer's settings can fix. `None` for an
/// unsigned commit.
pub fn render_signature_row(
    details: &CommitDetails,
    local: Option<&SignatureState>,
    github: Option<&Option<CommitVerification>>,
    active_email: &str,
    cx: &App,
) -> Option<AnyElement> {
    let format = details.signature_format?;
    let oid = details.oid.to_string();
    let badge = signature_badge(local, github);
    let color = badge_color(badge.status, cx);
    let muted = cx.theme().muted_foreground;
    let mut summary = format!("{} signature", format_label(format));
    if let Some(SignatureState::Checked(Some(signature))) = local
        && !signature.signer.is_empty()
    {
        summary.push_str(&format!(" · {}", signature.signer));
    }
    let checking = matches!(local, Some(SignatureState::Checking));
    let fixable = matches!(
        github,
        Some(Some(verification)) if !verification.verified && fixable_in_settings(&verification.reason)
    ) && details
        .committer
        .email
        .trim()
        .eq_ignore_ascii_case(active_email.trim());
    let details_text: SharedString = signature_details_text(format, local, github).into();
    Some(
        v_flex()
            .id(keyed_id("commit-signature", oid.clone()))
            .gap_1()
            .child(
                h_flex()
                    .gap_1p5()
                    .items_center()
                    .child(
                        Icon::new(badge_icon(badge.status))
                            .xsmall()
                            .text_color(color),
                    )
                    .child(
                        div()
                            .px_2()
                            .rounded_full()
                            .border_1()
                            .border_color(color)
                            .text_color(color)
                            .text_xs()
                            .child(Label::new(badge_label(badge.status))),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .text_color(muted)
                            .child(summary),
                    )
                    .when(checking, |this| this.child(Spinner::new().xsmall())),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(muted)
                    .child(badge.explanation.clone()),
            )
            .child(
                h_flex()
                    .gap_1()
                    .child(
                        Button::new(keyed_id("commit-signature-details", oid))
                            .ghost()
                            .xsmall()
                            .label("Details")
                            .on_click(move |_, window, cx| {
                                show_details("Signature".into(), details_text.clone(), window, cx)
                            }),
                    )
                    .when(fixable, |this| {
                        this.child(
                            Button::new("commit-signature-fix")
                                .ghost()
                                .xsmall()
                                .label("Fix in Settings")
                                .on_click(|_, window, cx| {
                                    window.dispatch_action(Box::new(crate::ManageProfiles), cx)
                                }),
                        )
                    }),
            )
            .into_any_element(),
    )
}

/// The shield shown next to a signed commit in the graph.
pub fn render_signature_icon(oid: Oid, badge: &SignatureBadge, cx: &App) -> AnyElement {
    let explanation = badge.explanation.clone();
    div()
        .id(keyed_id("commit-signature-icon", oid.to_string()))
        .flex_none()
        .child(
            Icon::new(badge_icon(badge.status))
                .xsmall()
                .text_color(badge_color(badge.status, cx)),
        )
        .tooltip(move |window, cx| Tooltip::new(explanation.clone()).build(window, cx))
        .test_support()
        .into_any_element()
}

/// Whether GitHub knows the profile's signing key.
#[derive(Clone, Debug, PartialEq, Eq)]
enum GitHubKeyState {
    /// Signing is off or no key is chosen: nothing to check.
    Idle,
    NotSignedIn,
    Checking,
    OnGitHub,
    Missing,
    Adding,
    /// The sign-in lacks the scope to read or add signing keys.
    NeedsPermission,
    Failed(SharedString),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum TestState {
    Idle,
    Running,
    Passed(SharedString),
    /// A summary and the full output.
    Failed(SharedString, SharedString),
}

/// What the GitHub check last looked at: login, sign-in count, format, key.
type GitHubKeyInput = (String, u64, SigningFormat, String);

fn github_failure(error: GitHubError) -> GitHubKeyState {
    match error {
        GitHubError::MissingScope(_) => GitHubKeyState::NeedsPermission,
        GitHubError::Unauthorized => {
            GitHubKeyState::Failed("GitHub no longer accepts this sign-in. Sign in again.".into())
        }
        error => GitHubKeyState::Failed(error.to_string().into()),
    }
}

/// Whether GitHub counts commits with `email` as `account`'s: a verified
/// address of the account or one of its noreply addresses.
fn email_counts_on_github(email: &str, emails: &[Email], account: &GitHubAccount) -> bool {
    let email = email.trim();
    let noreply = [
        format!(
            "{}+{}@users.noreply.github.com",
            account.user_id, account.login
        ),
        format!("{}@users.noreply.github.com", account.login),
    ];
    emails
        .iter()
        .any(|known| known.verified && known.email.eq_ignore_ascii_case(email))
        || noreply
            .iter()
            .any(|known| known.eq_ignore_ascii_case(email))
}

/// The OpenPGP key ids GitHub may list for `signing`: the selected key's own
/// and its subkeys', or the configured value itself.
fn gpg_key_ids(signing: &SigningConfig, selected: Option<&GpgSecretKey>) -> Vec<String> {
    match selected {
        Some(key) => std::iter::once(key.key_id.clone())
            .chain(key.subkey_ids.iter().cloned())
            .collect(),
        None => {
            let key = signing.key.trim();
            vec![
                key.strip_prefix("0x")
                    .unwrap_or(key)
                    .trim_end_matches('!')
                    .to_uppercase(),
            ]
        }
    }
}

fn gpg_key_on_github(local_ids: &[String], github_id: &str) -> bool {
    let github_id = github_id.to_uppercase();
    !github_id.is_empty()
        && local_ids
            .iter()
            .any(|local| local.to_uppercase().ends_with(&github_id))
}

/// The first of `id_ed25519_signing`, `id_ed25519_signing_2`, … that names
/// neither a key nor a public key in `directory`.
fn free_key_name(directory: &Path) -> String {
    (1..)
        .map(|number| match number {
            1 => "id_ed25519_signing".to_string(),
            number => format!("id_ed25519_signing_{number}"),
        })
        .find(|name| {
            !directory.join(name).exists() && !directory.join(format!("{name}.pub")).exists()
        })
        .unwrap_or_default()
}

fn ssh_key_error(name: &str, directory: &Path, passphrase: &str, confirm: &str) -> Option<String> {
    let name = name.trim();
    if name.is_empty() {
        return Some("Enter a name for the key file.".into());
    }
    if name.contains(['/', '\\']) {
        return Some("The name can't contain / or \\.".into());
    }
    if directory.join(name).exists() || directory.join(format!("{name}.pub")).exists() {
        return Some(format!("A key named {name} already exists."));
    }
    (passphrase != confirm).then(|| "The passphrases don't match.".into())
}

/// Creates `~/.ssh`, readable only by its owner as ssh expects.
fn create_ssh_directory(directory: &Path) -> std::io::Result<()> {
    if directory.is_dir() {
        return Ok(());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(directory)
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(directory)
    }
}

fn gnupg_download_url() -> &'static str {
    if cfg!(target_os = "macos") {
        "https://gpgtools.org"
    } else if cfg!(windows) {
        "https://gpg4win.org"
    } else {
        "https://gnupg.org/download/"
    }
}

fn expiry_label(expires: Option<i64>) -> String {
    match expires.and_then(|seconds| chrono::DateTime::from_timestamp(seconds, 0)) {
        Some(date) => format!(
            "expires {}",
            date.with_timezone(&chrono::Local).format("%Y-%m-%d")
        ),
        None => "expires never".to_string(),
    }
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

/// The PATH git was found with, for running gpg the same way.
fn tool_path_env(cx: &App) -> Option<OsString> {
    AppServices::global(cx)
        .git
        .as_ref()
        .and_then(|git| git.path_env().map(|path| path.to_os_string()))
}

/// A row like `ui::setting_row` whose description can be any element.
fn row(
    title: &'static str,
    description: Option<AnyElement>,
    control: Option<AnyElement>,
) -> AnyElement {
    h_flex()
        .w_full()
        .justify_between()
        .gap_4()
        .py_2()
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_0p5()
                .child(div().text_sm().child(title))
                .children(description),
        )
        .children(control.map(|control| div().flex_none().child(control)))
        .into_any_element()
}

fn note(text: impl Into<SharedString>, color: gpui_kit::Hsla) -> AnyElement {
    div()
        .text_xs()
        .text_color(color)
        .child(text.into())
        .into_any_element()
}

/// The signing setup of one profile: format, key (pick, generate or
/// choose), which objects to sign, the key on GitHub, and a test.
/// Changes save as they're made.
pub struct SigningSetup {
    profile_id: String,
    /// Public key files and their keys; `None` when unreadable.
    ssh_keys: Vec<(PathBuf, Option<SshPublicKey>)>,
    /// `None` while loading or without GnuPG.
    gpg_keys: Option<Result<Vec<GpgSecretKey>, SharedString>>,
    configured: Option<ConfiguredSigning>,
    /// `gpg.format` values in the user's Git configuration that make Git
    /// refuse to sign.
    invalid_formats: Vec<InvalidGpgFormat>,
    github: GitHubKeyState,
    emails: Option<Vec<Email>>,
    github_key: Option<GitHubKeyInput>,
    test: TestState,
    loaded_tools: SigningTools,
    ssh_task: Task<()>,
    gpg_task: Task<()>,
    github_task: Task<()>,
    test_task: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl SigningSetup {
    pub fn new(profile_id: String, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut setup = Self {
            profile_id,
            ssh_keys: Vec::new(),
            gpg_keys: None,
            configured: None,
            invalid_formats: Vec::new(),
            github: GitHubKeyState::Idle,
            emails: None,
            github_key: None,
            test: TestState::Idle,
            loaded_tools: AppServices::global(cx).signing_tools.clone(),
            ssh_task: Task::ready(()),
            gpg_task: Task::ready(()),
            github_task: Task::ready(()),
            test_task: Task::ready(()),
            _subscriptions: vec![cx.observe_global::<AppServices>(|this, cx| this.sync(cx))],
        };
        setup.load_ssh_keys(cx);
        setup.load_gpg_keys(cx);
        setup.check_github(true, cx);
        setup
    }

    fn profile(&self, cx: &App) -> Option<Profile> {
        find_profile(&self.profile_id, cx)
    }

    fn sync(&mut self, cx: &mut Context<Self>) {
        let tools = &AppServices::global(cx).signing_tools;
        if *tools != self.loaded_tools {
            self.loaded_tools = tools.clone();
            self.load_ssh_keys(cx);
            self.load_gpg_keys(cx);
        }
        self.check_github(false, cx);
        cx.notify();
    }

    /// Lists `~/.ssh` key pairs plus the profile's own key, and reads the
    /// global git configuration's signing.
    fn load_ssh_keys(&mut self, cx: &mut Context<Self>) {
        let own_key = self
            .profile(cx)
            .and_then(|profile| profile.signing)
            .and_then(|signing| signing::ssh_public_key_path(&signing));
        let task = cx.background_spawn(async move {
            let mut paths: Vec<PathBuf> = profile::detect_home_ssh_keys()
                .into_iter()
                .map(|private| {
                    let mut public = private.into_os_string();
                    public.push(".pub");
                    PathBuf::from(public)
                })
                .collect();
            if let Some(own_key) = own_key
                && !paths.contains(&own_key)
            {
                paths.push(own_key);
            }
            let keys: Vec<(PathBuf, Option<SshPublicKey>)> = paths
                .into_iter()
                .map(|path| {
                    let key = SshPublicKey::read(&path).ok();
                    (path, key)
                })
                .collect();
            (
                keys,
                ryft_git::configured_signing(),
                ryft_git::invalid_gpg_formats(),
            )
        });
        self.ssh_task = cx.spawn(async move |this, cx| {
            let (keys, configured, invalid_formats) = task.await;
            this.update(cx, |this, cx| {
                this.ssh_keys = keys;
                this.configured = configured;
                this.invalid_formats = invalid_formats;
                this.select_default_key(SigningFormat::Ssh, cx);
                cx.notify();
            })
            .log_err();
        });
    }

    fn load_gpg_keys(&mut self, cx: &mut Context<Self>) {
        let Some(gpg) = self.loaded_tools.gpg.as_ref().map(|tool| tool.path.clone()) else {
            self.gpg_keys = None;
            self.gpg_task = Task::ready(());
            return;
        };
        let path_env = tool_path_env(cx);
        let task = cx.background_spawn(async move {
            ryft_git::list_gpg_secret_keys(&gpg, path_env.as_deref())
                .map_err(|error| SharedString::from(error.to_string()))
        });
        self.gpg_task = cx.spawn(async move |this, cx| {
            let keys = task.await;
            this.update(cx, |this, cx| {
                this.gpg_keys = Some(keys);
                this.select_default_key(SigningFormat::OpenPgp, cx);
                // The GitHub check compares the loaded key's ids.
                if this.signing_format(cx) == Some(SigningFormat::OpenPgp) {
                    this.check_github(true, cx);
                }
                cx.notify();
            })
            .log_err();
        });
    }

    fn signing_format(&self, cx: &App) -> Option<SigningFormat> {
        self.profile(cx)?.signing.map(|signing| signing.format)
    }

    /// The key a profile switching to `format` starts with: the first SSH
    /// key, or the first OpenPGP key with the author's email.
    fn default_key(&self, format: SigningFormat, profile: &Profile) -> String {
        match format {
            SigningFormat::Ssh => self
                .ssh_keys
                .first()
                .map(|(path, _)| path.display().to_string())
                .unwrap_or_default(),
            SigningFormat::OpenPgp => {
                let Some(Ok(keys)) = &self.gpg_keys else {
                    return String::new();
                };
                let email = profile.author_email.trim().to_lowercase();
                keys.iter()
                    .find(|key| {
                        !email.is_empty()
                            && key
                                .user_ids
                                .iter()
                                .any(|user_id| user_id.to_lowercase().contains(&email))
                    })
                    .or_else(|| keys.first())
                    .map(|key| key.fingerprint.clone())
                    .unwrap_or_default()
            }
        }
    }

    /// Picks a key for a profile that signs in `format` without one.
    fn select_default_key(&mut self, format: SigningFormat, cx: &mut Context<Self>) {
        let Some(profile) = self.profile(cx) else {
            return;
        };
        if profile
            .signing
            .as_ref()
            .is_some_and(|signing| signing.format == format && !signing.has_key())
        {
            let key = self.default_key(format, &profile);
            if !key.is_empty() {
                self.set_key(key, cx);
            }
        }
    }

    fn set_key(&mut self, key: String, cx: &mut Context<Self>) {
        update_profile(&self.profile_id, cx, |profile| {
            if let Some(signing) = &mut profile.signing {
                signing.key = key;
            }
        });
        self.test = TestState::Idle;
        cx.notify();
    }

    fn set_format(&mut self, format: Option<SigningFormat>, cx: &mut Context<Self>) {
        let Some(profile) = self.profile(cx) else {
            return;
        };
        if profile.signing.as_ref().map(|signing| signing.format) == format {
            return;
        }
        let key = format
            .map(|format| self.default_key(format, &profile))
            .unwrap_or_default();
        update_profile(&self.profile_id, cx, |profile| {
            let previous = profile.signing.take();
            profile.signing = format.map(|format| SigningConfig {
                format,
                key,
                sign_commits: previous.as_ref().is_none_or(|signing| signing.sign_commits),
                sign_tags: previous.as_ref().is_none_or(|signing| signing.sign_tags),
            });
        });
        self.test = TestState::Idle;
        cx.notify();
    }

    fn update_signing(&mut self, cx: &mut Context<Self>, change: impl FnOnce(&mut SigningConfig)) {
        update_profile(&self.profile_id, cx, |profile| {
            if let Some(signing) = &mut profile.signing {
                change(signing);
            }
        });
    }

    /// The loaded OpenPGP key the profile signs with.
    fn selected_gpg_key(&self, signing: &SigningConfig) -> Option<&GpgSecretKey> {
        let Some(Ok(keys)) = &self.gpg_keys else {
            return None;
        };
        signing
            .has_key()
            .then(|| keys.iter().find(|key| key.matches(&signing.key)))
            .flatten()
    }

    /// Checks whether GitHub knows the key, when the account, format or key
    /// changed since the last check (or always with `force`).
    fn check_github(&mut self, force: bool, cx: &mut Context<Self>) {
        let Some(profile) = self.profile(cx) else {
            return;
        };
        let sign_ins = AppServices::global(cx).github.sign_ins();
        let signing = profile.signing.clone().filter(|signing| signing.has_key());
        let input = profile
            .github
            .as_ref()
            .zip(signing.as_ref())
            .map(|(account, signing)| {
                (
                    account.login.clone(),
                    sign_ins,
                    signing.format,
                    signing.key.trim().to_string(),
                )
            });
        if !force && input == self.github_key {
            return;
        }
        self.github_key = input;
        self.emails = None;
        let (Some(signing), Some(credentials)) = (signing, Credentials::for_profile(&profile, cx))
        else {
            self.github = if profile.github.is_none() {
                GitHubKeyState::NotSignedIn
            } else {
                GitHubKeyState::Idle
            };
            self.github_task = Task::ready(());
            cx.notify();
            return;
        };
        let gpg_ids = gpg_key_ids(&signing, self.selected_gpg_key(&signing));
        self.github = GitHubKeyState::Checking;
        let task = cx.background_spawn(async move {
            let client = credentials.client().map_err(github_failure)?;
            let on_github =
                match signing.format {
                    SigningFormat::Ssh => {
                        let key = signing::ssh_public_key(&signing).ok_or_else(|| {
                            GitHubKeyState::Failed("Couldn't read the public key.".into())
                        })?;
                        client
                            .ssh_signing_keys()
                            .map_err(github_failure)?
                            .iter()
                            .any(|known| key.same_key(&known.key))
                    }
                    SigningFormat::OpenPgp => client
                        .gpg_keys()
                        .map_err(github_failure)?
                        .iter()
                        .any(|known| {
                            gpg_key_on_github(&gpg_ids, &known.key_id)
                                || known
                                    .subkeys
                                    .iter()
                                    .any(|subkey| gpg_key_on_github(&gpg_ids, &subkey.key_id))
                        }),
                };
            let emails = client.emails().log_err().flatten();
            Ok::<_, GitHubKeyState>((on_github, emails))
        });
        self.github_task = cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                match result {
                    Ok((on_github, emails)) => {
                        this.github = if on_github {
                            GitHubKeyState::OnGitHub
                        } else {
                            GitHubKeyState::Missing
                        };
                        this.emails = emails;
                    }
                    Err(state) => this.github = state,
                }
                cx.notify();
            })
            .log_err();
        });
        cx.notify();
    }

    fn add_to_github(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(profile) = self.profile(cx) else {
            return;
        };
        let (Some(signing), Some(credentials)) = (
            profile.signing.clone().filter(|signing| signing.has_key()),
            Credentials::for_profile(&profile, cx),
        ) else {
            return;
        };
        let login = credentials.login().to_string();
        let gpg = self.loaded_tools.gpg.as_ref().map(|tool| tool.path.clone());
        let path_env = tool_path_env(cx);
        let selected = self.selected_gpg_key(&signing).cloned();
        let author_name = profile.author_name.trim().to_string();
        self.github = GitHubKeyState::Adding;
        cx.notify();
        let task = cx.background_spawn(async move {
            let client = credentials.client().map_err(github_failure)?;
            match signing.format {
                SigningFormat::Ssh => {
                    let (text, fallback_title) = if signing::is_literal_ssh_key(&signing.key) {
                        let key = signing.key.trim();
                        (
                            key.strip_prefix("key::").unwrap_or(key).to_string(),
                            "SSH key".to_string(),
                        )
                    } else {
                        let path = signing::ssh_public_key_path(&signing).unwrap_or_default();
                        let text = std::fs::read_to_string(&path).map_err(|error| {
                            GitHubKeyState::Failed(
                                format!("Couldn't read {}: {error}", path.display()).into(),
                            )
                        })?;
                        (text, file_name(&path))
                    };
                    let key = SshPublicKey::parse(&text).ok_or_else(|| {
                        GitHubKeyState::Failed("The key isn't an SSH public key.".into())
                    })?;
                    let title = if key.comment.is_empty() {
                        fallback_title
                    } else {
                        key.comment.clone()
                    };
                    client
                        .add_ssh_signing_key(&format!("{title} (Ryft)"), text.trim())
                        .map_err(github_failure)?;
                }
                SigningFormat::OpenPgp => {
                    let gpg =
                        gpg.ok_or_else(|| GitHubKeyState::Failed("GnuPG wasn't found.".into()))?;
                    let fingerprint = selected.as_ref().map_or_else(
                        || signing.key.trim().to_string(),
                        |key| key.fingerprint.clone(),
                    );
                    let name = selected
                        .as_ref()
                        .and_then(|key| key.user_ids.first().cloned())
                        .unwrap_or(author_name);
                    let armored =
                        ryft_git::export_gpg_public_key(&gpg, path_env.as_deref(), &fingerprint)
                            .map_err(|error| GitHubKeyState::Failed(error.to_string().into()))?;
                    client
                        .add_gpg_key(&format!("{name} (Ryft)"), &armored)
                        .map_err(github_failure)?;
                }
            }
            Ok::<_, GitHubKeyState>(())
        });
        self.github_task = cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |this, window, cx| {
                match result {
                    Ok(()) => {
                        this.github = GitHubKeyState::OnGitHub;
                        github::note_signing_key_added(cx);
                        window.push_notification(
                            Notification::success(format!(
                                "Added the signing key to {login} on GitHub"
                            )),
                            cx,
                        );
                    }
                    Err(state) => this.github = state,
                }
                cx.notify();
            })
            .log_err();
        });
    }

    /// Why Test Signing can't run, if it can't.
    fn test_blocker(&self, profile: &Profile, cx: &App) -> Option<&'static str> {
        if !profile
            .signing
            .as_ref()
            .is_some_and(|signing| signing.has_key())
        {
            Some("Choose a key first.")
        } else if !profile.has_identity() {
            Some("Enter the profile's author name and email first.")
        } else if AppServices::global(cx).git.is_none() {
            Some("Git isn't available.")
        } else {
            None
        }
    }

    fn run_test(&mut self, cx: &mut Context<Self>) {
        let Some(profile) = self.profile(cx) else {
            return;
        };
        let services = AppServices::global(cx);
        let Some(git) = services.git.clone() else {
            return;
        };
        let tools = services.signing_tools.clone();
        let askpass = services.askpass.clone();
        let profiles = services.profiles.profiles.clone();
        let config_dir = services.config.directory().to_path_buf();
        let tokens = GitHubTokens::for_app(cx);
        self.test = TestState::Running;
        cx.notify();
        let task = cx.background_spawn(async move {
            let (context, session) =
                profile::exec_context(&profile, &[], &tokens, &tools, askpass.as_ref(), true)
                    .map_err(|error| GitError::Invalid(error.to_string()))?;
            let verify = signing::verification_context(&profiles, &tools, &config_dir);
            match ryft_git::test_signing(&git, &context, &verify) {
                Ok(signature) => {
                    let passphrases = session
                        .map(|session| session.take_pending_passphrases())
                        .unwrap_or_default();
                    Ok((signature, passphrases))
                }
                Err(error) => {
                    signing::forget_rejected_passphrases(
                        &error,
                        session.as_ref(),
                        &profile.id,
                        tokens.secrets(),
                    );
                    Err(error)
                }
            }
        });
        self.test_task = cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.test = match result {
                    Ok((signature, passphrases)) => {
                        if !passphrases.is_empty() {
                            save_pending_passphrases(passphrases, cx);
                        }
                        let output: SharedString = signature.output.clone().into();
                        let works = matches!(
                            signature.check,
                            SignatureCheck::Good | SignatureCheck::GoodUnknownValidity
                        );
                        let badge = signature_badge(
                            Some(&SignatureState::Checked(Some(Arc::new(signature)))),
                            None,
                        );
                        if works {
                            TestState::Passed(badge.explanation)
                        } else {
                            TestState::Failed(badge.explanation, output)
                        }
                    }
                    Err(error) => {
                        let (summary, details) = match &error {
                            GitError::Command(command) if !command.stderr.trim().is_empty() => {
                                (command.to_string(), command.stderr.clone())
                            }
                            error => (error.to_string(), error.to_string()),
                        };
                        TestState::Failed(summary.into(), details.into())
                    }
                };
                cx.notify();
            })
            .log_err();
        });
    }

    /// Removes the `gpg.format` values Git rejects from the user's Git
    /// configuration.
    fn repair_git_config(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(git) = AppServices::global(cx).git.clone() else {
            return;
        };
        let invalid = self.invalid_formats.clone();
        let task = cx.background_spawn(async move {
            invalid
                .iter()
                .try_for_each(|entry| ryft_git::remove_invalid_gpg_format(&git, entry))
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |this, window, cx| {
                if let Err(error) = result {
                    crate::telemetry::error_shown(ErrorArea::Signing, None, cx);
                    window.push_notification(
                        Notification::error(error.to_string())
                            .title("Couldn't change the Git configuration")
                            .autohide(false),
                        cx,
                    );
                }
                this.test = TestState::Idle;
                this.load_ssh_keys(cx);
            })
            .log_err();
        })
        .detach();
    }

    fn choose_ssh_key(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Use".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = paths.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let public = if path.as_os_str().to_string_lossy().ends_with(".pub") {
                Some(path)
            } else {
                let mut public = path.into_os_string();
                public.push(".pub");
                let public = PathBuf::from(public);
                public.is_file().then_some(public)
            };
            this.update_in(cx, |this, window, cx| match public {
                Some(public) => {
                    this.set_key(public.display().to_string(), cx);
                    this.load_ssh_keys(cx);
                }
                None => window.push_notification(
                    Notification::warning(
                        "Ryft needs the public key (.pub) next to the private key.",
                    ),
                    cx,
                ),
            })
            .log_err();
        })
        .detach();
    }

    fn open_generate_ssh_key(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(profile) = self.profile(cx) else {
            return;
        };
        let services = AppServices::global(cx);
        let Some(ssh_keygen) = services
            .signing_tools
            .ssh_keygen
            .as_ref()
            .map(|tool| tool.path.clone())
        else {
            return;
        };
        let askpass = services.askpass.clone();
        let Some(directory) = std::env::home_dir().map(|home| home.join(".ssh")) else {
            window.push_notification(
                Notification::error("Ryft couldn't find your home folder."),
                cx,
            );
            return;
        };
        let name = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("id_ed25519_signing")
                .default_value(free_key_name(&directory))
        });
        let comment = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("name@example.com")
                .default_value(profile.author_email.trim().to_string())
        });
        let passphrase = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder("Optional")
        });
        let confirm = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder("Repeat the passphrase")
        });
        let remember = cx.new(|_| true);
        let setup = cx.entity().downgrade();
        let profile_id = profile.id.clone();
        let can_protect = askpass.is_some();
        window.open_dialog(cx, move |dialog, _, cx| {
            let passphrase_text = passphrase.read(cx).value().to_string();
            let error = ssh_key_error(
                &name.read(cx).value(),
                &directory,
                &passphrase_text,
                &confirm.read(cx).value(),
            );
            let remember_checked = *remember.read(cx);
            let toggle = remember.clone();
            let ok = (
                name.clone(),
                comment.clone(),
                passphrase.clone(),
                confirm.clone(),
                remember.clone(),
            );
            let directory = directory.clone();
            let ssh_keygen = ssh_keygen.clone();
            let askpass = askpass.clone();
            let setup = setup.clone();
            let profile_id = profile_id.clone();
            let muted = cx.theme().muted_foreground;
            let label = move |text: &'static str| div().text_xs().text_color(muted).child(text);
            dialog
                .title("Generate SSH Signing Key")
                .w(px(460.))
                .child(
                    v_flex()
                        .gap_3()
                        .child(
                            v_flex()
                                .gap_1()
                                .child(label("File name in ~/.ssh"))
                                .child(Input::new(&name).id("generate-key-name")),
                        )
                        .child(
                            v_flex()
                                .gap_1()
                                .child(label("Comment"))
                                .child(Input::new(&comment).id("generate-key-comment")),
                        )
                        .when(can_protect, |this| {
                            this.child(
                                v_flex()
                                    .gap_1()
                                    .child(label("Passphrase"))
                                    .child(Input::new(&passphrase).id("generate-key-passphrase"))
                                    .child(Input::new(&confirm).id("generate-key-confirm")),
                            )
                        })
                        .when(!passphrase_text.is_empty(), |this| {
                            this.child(
                                Checkbox::new("generate-key-remember")
                                    .label("Remember passphrase in the system keychain")
                                    .checked(remember_checked)
                                    .on_change(move |checked: &bool, _, cx| {
                                        let checked = *checked;
                                        toggle.update(cx, |value, cx| {
                                            *value = checked;
                                            cx.notify();
                                        });
                                    }),
                            )
                        })
                        .when_some(error, |this, error| {
                            this.child(note(error, cx.theme().danger))
                        }),
                )
                .footer(dialog_buttons("Generate"))
                .on_ok(move |_, window, cx| {
                    let (name, comment, passphrase, confirm, remember) = &ok;
                    let name = name.read(cx).value().trim().to_string();
                    let passphrase = passphrase.read(cx).value().to_string();
                    if ssh_key_error(&name, &directory, &passphrase, &confirm.read(cx).value())
                        .is_some()
                    {
                        return false;
                    }
                    let request = GenerateSshKey {
                        ssh_keygen: ssh_keygen.clone(),
                        directory: directory.clone(),
                        private_key: directory.join(&name),
                        comment: comment.read(cx).value().trim().to_string(),
                        passphrase,
                        remember: *remember.read(cx),
                        profile_id: profile_id.clone(),
                    };
                    generate_ssh_key(request, askpass.clone(), setup.clone(), window, cx);
                    true
                })
        });
    }

    fn open_generate_gpg_key(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(profile) = self.profile(cx) else {
            return;
        };
        let Some(gpg) = self.loaded_tools.gpg.as_ref().map(|tool| tool.path.clone()) else {
            return;
        };
        let path_env = tool_path_env(cx);
        let name = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Ada Lovelace")
                .default_value(profile.author_name.trim().to_string())
        });
        let email = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("ada@example.com")
                .default_value(profile.author_email.trim().to_string())
        });
        let passphrase = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder("Optional")
        });
        let confirm = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder("Repeat the passphrase")
        });
        let expiry: Entity<&'static str> = cx.new(|_| "2y");
        let setup = cx.entity().downgrade();
        let profile_id = profile.id.clone();
        window.open_dialog(cx, move |dialog, _, cx| {
            let email_text = email.read(cx).value().trim().to_string();
            let error = if !email_text.contains('@') {
                Some("Enter an email address containing “@”.")
            } else if passphrase.read(cx).value() != confirm.read(cx).value() {
                Some("The passphrases don't match.")
            } else {
                None
            };
            let selected_expiry = *expiry.read(cx);
            let set_expiry = expiry.clone();
            let ok = (
                name.clone(),
                email.clone(),
                passphrase.clone(),
                confirm.clone(),
                expiry.clone(),
            );
            let gpg = gpg.clone();
            let path_env = path_env.clone();
            let setup = setup.clone();
            let profile_id = profile_id.clone();
            let muted = cx.theme().muted_foreground;
            let label = move |text: &'static str| div().text_xs().text_color(muted).child(text);
            dialog
                .title("Generate OpenPGP Key")
                .w(px(460.))
                .child(
                    v_flex()
                        .gap_3()
                        .child(
                            v_flex()
                                .gap_1()
                                .child(label("Name"))
                                .child(Input::new(&name).id("generate-gpg-name")),
                        )
                        .child(
                            v_flex()
                                .gap_1()
                                .child(label("Email"))
                                .child(Input::new(&email).id("generate-gpg-email")),
                        )
                        .child(v_flex().gap_1().child(label("Expires after")).child(
                            h_flex().child(ui::segmented(
                                "generate-gpg-expiry",
                                &[
                                    ("1y", "1y", "1 year"),
                                    ("2y", "2y", "2 years"),
                                    ("never", "never", "Never"),
                                ],
                                selected_expiry,
                                move |value, _, cx| {
                                    set_expiry.update(cx, |expiry, cx| {
                                        *expiry = value;
                                        cx.notify();
                                    })
                                },
                            )),
                        ))
                        .child(
                            v_flex()
                                .gap_1()
                                .child(label("Passphrase"))
                                .child(Input::new(&passphrase).id("generate-gpg-passphrase"))
                                .child(Input::new(&confirm).id("generate-gpg-confirm")),
                        )
                        .child(note(
                            "GnuPG asks for this passphrase in its own window when you sign.",
                            muted,
                        ))
                        .when_some(error, |this, error| {
                            this.child(note(error, cx.theme().danger))
                        }),
                )
                .footer(dialog_buttons("Generate"))
                .on_ok(move |_, window, cx| {
                    let (name, email, passphrase, confirm, expiry) = &ok;
                    let name = name.read(cx).value().trim().to_string();
                    let email = email.read(cx).value().trim().to_string();
                    let passphrase = passphrase.read(cx).value().to_string();
                    if !email.contains('@') || passphrase != confirm.read(cx).value() {
                        return false;
                    }
                    let user_id = if name.is_empty() {
                        format!("<{email}>")
                    } else {
                        format!("{name} <{email}>")
                    };
                    let expiry = *expiry.read(cx);
                    let gpg = gpg.clone();
                    let path_env = path_env.clone();
                    let task = cx.background_spawn(async move {
                        ryft_git::generate_gpg_key(
                            &gpg,
                            path_env.as_deref(),
                            &user_id,
                            expiry,
                            &passphrase,
                        )
                    });
                    let setup = setup.clone();
                    let profile_id = profile_id.clone();
                    let window_handle = window.window_handle();
                    cx.spawn(async move |cx| {
                        let result = task.await;
                        cx.update(|cx| match result {
                            Ok(fingerprint) => {
                                start_signing_with(
                                    &profile_id,
                                    SigningFormat::OpenPgp,
                                    fingerprint,
                                    cx,
                                );
                                setup
                                    .update(cx, |setup, cx| setup.load_gpg_keys(cx))
                                    .log_err();
                            }
                            Err(error) => report_generate_failure(window_handle, error, cx),
                        });
                    })
                    .detach();
                    true
                })
        });
    }
}

/// What the Generate SSH Key dialog asked for.
struct GenerateSshKey {
    ssh_keygen: PathBuf,
    directory: PathBuf,
    private_key: PathBuf,
    comment: String,
    passphrase: String,
    remember: bool,
    profile_id: String,
}

fn generate_ssh_key(
    request: GenerateSshKey,
    askpass: Option<crate::git_helpers::AskpassServer>,
    setup: gpui_kit::WeakEntity<SigningSetup>,
    window: &mut Window,
    cx: &mut App,
) {
    let GenerateSshKey {
        ssh_keygen,
        directory,
        private_key,
        comment,
        passphrase,
        remember,
        profile_id,
    } = request;
    let key_path = private_key.display().to_string();
    let task = {
        let key_path = key_path.clone();
        let passphrase = passphrase.clone();
        let profile_id = profile_id.clone();
        cx.background_spawn(async move {
            create_ssh_directory(&directory)?;
            // The askpass session answers ssh-keygen's passphrase prompts, so
            // the passphrase stays off the command line.
            let session = askpass
                .as_ref()
                .filter(|_| !passphrase.is_empty())
                .map(|server| {
                    let handle = server.register(SessionContext {
                        profile_id,
                        passphrases: vec![(key_path, passphrase)],
                        interactive: false,
                        ..SessionContext::default()
                    });
                    let env = server.env(&handle);
                    (handle, env)
                });
            ryft_git::generate_ssh_key(
                &ssh_keygen,
                &private_key,
                &comment,
                session.as_ref().map(|(_, env)| env.as_slice()),
            )
        })
    };
    let window_handle = window.window_handle();
    cx.spawn(async move |cx| {
        let result = task.await;
        cx.update(|cx| match result {
            Ok(()) => {
                start_signing_with(
                    &profile_id,
                    SigningFormat::Ssh,
                    format!("{key_path}.pub"),
                    cx,
                );
                if remember && !passphrase.is_empty() {
                    save_pending_passphrases(
                        vec![PendingPassphrase {
                            profile_id,
                            key_path,
                            passphrase,
                        }],
                        cx,
                    );
                }
                setup
                    .update(cx, |setup, cx| setup.load_ssh_keys(cx))
                    .log_err();
            }
            Err(error) => report_generate_failure(window_handle, error, cx),
        });
    })
    .detach();
}

/// Makes the profile sign with a newly generated key.
fn start_signing_with(profile_id: &str, format: SigningFormat, key: String, cx: &mut App) {
    update_profile(profile_id, cx, |profile| {
        let previous = profile.signing.take();
        profile.signing = Some(SigningConfig {
            format,
            key,
            sign_commits: previous.as_ref().is_none_or(|signing| signing.sign_commits),
            sign_tags: previous.as_ref().is_none_or(|signing| signing.sign_tags),
        });
    });
}

fn report_generate_failure(window: gpui_kit::AnyWindowHandle, error: GitError, cx: &mut App) {
    crate::telemetry::error_shown(ErrorArea::Signing, Some(error.telemetry_kind()), cx);
    window
        .update(cx, |_, window, cx| {
            window.push_notification(
                Notification::error(error.to_string())
                    .title("Couldn't generate the key")
                    .autohide(false),
                cx,
            )
        })
        .log_err();
}

impl SigningSetup {
    fn render_format(&self, signing: Option<&SigningConfig>, cx: &mut Context<Self>) -> AnyElement {
        let setup = cx.entity().downgrade();
        ui::setting_row(
            "Sign with",
            None,
            ui::segmented(
                "signing-format",
                &[
                    (None, "off", "Off"),
                    (Some(SigningFormat::Ssh), "ssh", "SSH"),
                    (Some(SigningFormat::OpenPgp), "openpgp", "OpenPGP"),
                ],
                signing.map(|signing| signing.format),
                move |format, _, cx| {
                    setup
                        .update(cx, |setup, cx| setup.set_format(format, cx))
                        .log_err();
                },
            ),
            cx,
        )
    }

    /// Explains a `gpg.format` value Git rejects and offers to remove it.
    fn render_invalid_format(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let invalid = self.invalid_formats.first()?;
        let warning = cx.theme().warning;
        let file = workdir_label(&invalid.path);
        let text = if invalid.value.trim().is_empty() {
            format!(
                "Git refuses to sign because {file} sets gpg.format to an empty value, which other Git apps can leave behind."
            )
        } else {
            format!(
                "Git refuses to sign because {file} sets gpg.format to “{}”, which Git doesn't accept.",
                invalid.value
            )
        };
        Some(
            h_flex()
                .gap_2()
                .py_2()
                .child(
                    Icon::new(IconName::TriangleAlert)
                        .small()
                        .text_color(warning),
                )
                .child(div().flex_1().min_w_0().child(note(text, warning)))
                .child(
                    Button::new("signing-repair-git-config")
                        .outline()
                        .small()
                        .label("Remove It")
                        .on_click(
                            cx.listener(|this, _, window, cx| this.repair_git_config(window, cx)),
                        ),
                )
                .into_any_element(),
        )
    }

    /// Offers the global git configuration's signing while signing is off.
    fn render_git_config(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let configured = self.configured.clone()?;
        let format = match configured.format.as_str() {
            "ssh" => SigningFormat::Ssh,
            "openpgp" => SigningFormat::OpenPgp,
            _ => return None,
        };
        let key = if configured.key.trim().is_empty() {
            "default".to_string()
        } else {
            configured.key.clone()
        };
        let text = format!(
            "Your Git configuration signs commits ({}, key {key}). Ryft follows it while signing is off here.",
            configured.format
        );
        let profile_id = self.profile_id.clone();
        Some(row(
            "Git configuration",
            Some(note(text, cx.theme().muted_foreground)),
            Some(
                Button::new("signing-use-git-config")
                    .outline()
                    .small()
                    .label("Use in This Profile")
                    .on_click(move |_, _, cx| {
                        let key = configured.key.trim().to_string();
                        update_profile(&profile_id, cx, |profile| {
                            profile.signing = Some(SigningConfig {
                                format,
                                key,
                                sign_commits: true,
                                sign_tags: true,
                            });
                        });
                    })
                    .into_any_element(),
            ),
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn key_tile(
        &self,
        id: gpui_kit::ElementId,
        icon: IconName,
        title: String,
        detail: String,
        selected: bool,
        key: String,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let (muted, primary, border, surface, radius) = (
            theme.muted_foreground,
            theme.primary,
            theme.border,
            theme.secondary,
            theme.radius_lg,
        );
        h_flex()
            .id(id)
            .w_full()
            .gap_3()
            .px_3()
            .py_2()
            .rounded(radius)
            .cursor_pointer()
            .bg(surface)
            .when(selected, |this| this.border_2().border_color(primary))
            .when(!selected, |this| this.border_1().border_color(border))
            .child(
                Icon::new(icon)
                    .small()
                    .text_color(if selected { primary } else { muted }),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(div().text_sm().font_medium().truncate().child(title))
                    .child(div().text_xs().text_color(muted).truncate().child(detail)),
            )
            .on_click(cx.listener(move |this, _, _, cx| this.set_key(key.clone(), cx)))
            .test_support()
            .into_any_element()
    }

    fn render_keys(&self, signing: &SigningConfig, cx: &mut Context<Self>) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let tool_missing = match signing.format {
            SigningFormat::Ssh => self.loaded_tools.ssh_keygen.is_none(),
            SigningFormat::OpenPgp => self.loaded_tools.gpg.is_none(),
        };
        if tool_missing {
            let content = match signing.format {
                SigningFormat::Ssh => note(
                    "ssh-keygen wasn't found. Install OpenSSH.",
                    cx.theme().warning,
                ),
                SigningFormat::OpenPgp => h_flex()
                    .gap_2()
                    .child(note("GnuPG wasn't found.", cx.theme().warning))
                    .child(
                        Button::new("signing-install-gpg")
                            .outline()
                            .small()
                            .label("Get GnuPG")
                            .on_click(|_, _, cx| cx.open_url(gnupg_download_url())),
                    )
                    .into_any_element(),
            };
            return v_flex()
                .gap_2()
                .py_2()
                .child(div().text_sm().child("Key"))
                .child(content)
                .into_any_element();
        }
        let mut tiles: Vec<AnyElement> = Vec::new();
        let mut any_selected = false;
        let mut list_note: Option<AnyElement> = None;
        match signing.format {
            SigningFormat::Ssh => {
                let selected_path = signing::ssh_public_key_path(signing);
                for (path, key) in &self.ssh_keys {
                    let selected = selected_path.as_deref() == Some(path.as_path());
                    any_selected |= selected;
                    let title = match key {
                        Some(key) if !key.comment.is_empty() => {
                            format!("{} · {}", key.label(), key.comment)
                        }
                        Some(key) => format!("{} · {}", key.label(), file_name(path)),
                        None => file_name(path),
                    };
                    tiles.push(self.key_tile(
                        keyed_id("signing-ssh-key", path.display().to_string()),
                        IconName::KeyRound,
                        title,
                        workdir_label(path),
                        selected,
                        path.display().to_string(),
                        cx,
                    ));
                }
                if tiles.is_empty() {
                    list_note = Some(note("No SSH keys in ~/.ssh yet.", muted));
                }
            }
            SigningFormat::OpenPgp => match &self.gpg_keys {
                None => {
                    list_note = Some(
                        h_flex()
                            .gap_2()
                            .child(Spinner::new().xsmall())
                            .child(note("Loading keys…", muted))
                            .into_any_element(),
                    )
                }
                Some(Err(error)) => list_note = Some(note(error.clone(), cx.theme().danger)),
                Some(Ok(keys)) => {
                    for key in keys {
                        let selected = signing.has_key() && key.matches(&signing.key);
                        any_selected |= selected;
                        let short = &key.fingerprint[key.fingerprint.len().saturating_sub(16)..];
                        tiles.push(
                            self.key_tile(
                                keyed_id("signing-gpg-key", key.fingerprint.clone()),
                                IconName::FileKey,
                                key.user_ids
                                    .first()
                                    .cloned()
                                    .unwrap_or_else(|| key.key_id.clone()),
                                format!("{short} · {}", expiry_label(key.expires)),
                                selected,
                                key.fingerprint.clone(),
                                cx,
                            ),
                        );
                    }
                    if tiles.is_empty() {
                        list_note = Some(note("No OpenPGP keys that can sign yet.", muted));
                    }
                }
            },
        }
        let current = (signing.has_key() && !any_selected)
            .then(|| note(format!("Current key: {}", signing.key.trim()), muted));
        v_flex()
            .gap_2()
            .py_2()
            .child(div().text_sm().child("Key"))
            .children(tiles)
            .children(list_note)
            .children(current)
            .when(!signing.has_key(), |this| {
                this.child(note(
                    "Choose or generate a key; Ryft signs nothing until then.",
                    cx.theme().warning,
                ))
            })
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("signing-generate-key")
                            .outline()
                            .small()
                            .label("Generate New Key…")
                            .on_click(cx.listener(|this, _, window, cx| {
                                match this.signing_format(cx) {
                                    Some(SigningFormat::Ssh) => {
                                        this.open_generate_ssh_key(window, cx)
                                    }
                                    Some(SigningFormat::OpenPgp) => {
                                        this.open_generate_gpg_key(window, cx)
                                    }
                                    None => {}
                                }
                            })),
                    )
                    .child(match signing.format {
                        SigningFormat::Ssh => Button::new("signing-choose-key")
                            .ghost()
                            .small()
                            .label("Choose…")
                            .on_click(
                                cx.listener(|this, _, window, cx| this.choose_ssh_key(window, cx)),
                            ),
                        SigningFormat::OpenPgp => Button::new("signing-refresh-keys")
                            .ghost()
                            .small()
                            .label("Refresh")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.gpg_keys = None;
                                this.load_gpg_keys(cx);
                                cx.notify();
                            })),
                    }),
            )
            .into_any_element()
    }

    fn render_switches(&self, signing: &SigningConfig, cx: &mut Context<Self>) -> Vec<AnyElement> {
        vec![
            ui::setting_row(
                "Sign commits",
                None,
                Switch::new("signing-sign-commits")
                    .checked(signing.sign_commits)
                    .on_change(cx.listener(|this, checked: &bool, _, cx| {
                        let checked = *checked;
                        this.update_signing(cx, |signing| signing.sign_commits = checked);
                    })),
                cx,
            ),
            ui::setting_row(
                "Sign tags",
                Some("Annotated tags you create in Ryft".into()),
                Switch::new("signing-sign-tags")
                    .checked(signing.sign_tags)
                    .on_change(cx.listener(|this, checked: &bool, _, cx| {
                        let checked = *checked;
                        this.update_signing(cx, |signing| signing.sign_tags = checked);
                    })),
                cx,
            ),
        ]
    }

    fn render_github(&self, profile: &Profile, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let (muted, danger, success) = (theme.muted_foreground, theme.danger, theme.success);
        let busy = |label: &'static str| {
            h_flex()
                .gap_2()
                .text_sm()
                .text_color(muted)
                .child(Spinner::new().xsmall())
                .child(label)
                .into_any_element()
        };
        let device_sign_in = |id: &'static str, label: &'static str, profile_id: String| {
            Button::new(id)
                .outline()
                .small()
                .label(label)
                .on_click(move |_, window, cx| {
                    github::open_device_sign_in(profile_id.clone(), window, cx)
                })
                .into_any_element()
        };
        let (description, control) = match &self.github {
            GitHubKeyState::Idle => (
                Some(note(
                    "Choose a key to check whether GitHub knows it.",
                    muted,
                )),
                None,
            ),
            GitHubKeyState::NotSignedIn => (
                Some(note(
                    "Sign in to GitHub on this profile to add the key to your account.",
                    muted,
                )),
                Some(device_sign_in(
                    "signing-github-sign-in",
                    "Sign In…",
                    profile.id.clone(),
                )),
            ),
            GitHubKeyState::Checking => (None, Some(busy("Checking…"))),
            GitHubKeyState::Adding => (None, Some(busy("Adding…"))),
            GitHubKeyState::OnGitHub => (
                None,
                Some(
                    h_flex()
                        .gap_1p5()
                        .text_sm()
                        .child(Icon::new(IconName::CircleCheck).small().text_color(success))
                        .child(Label::new(format!(
                            "Added to {}",
                            profile
                                .github
                                .as_ref()
                                .map_or("GitHub", |account| account.login.as_str())
                        )))
                        .into_any_element(),
                ),
            ),
            GitHubKeyState::Missing => (
                Some(note(
                    "GitHub shows your commits as Unverified until the key is added.",
                    muted,
                )),
                Some(
                    Button::new("signing-add-to-github")
                        .primary()
                        .small()
                        .label("Add to GitHub")
                        .on_click(cx.listener(|this, _, window, cx| this.add_to_github(window, cx)))
                        .into_any_element(),
                ),
            ),
            GitHubKeyState::NeedsPermission => {
                match profile.github.as_ref().map(|account| account.token_source) {
                    Some(TokenSource::GithubCli) => (
                        Some(
                            v_flex()
                                .gap_1()
                                .child(note(
                                    "The GitHub CLI's sign-in can't manage signing keys. Run:",
                                    muted,
                                ))
                                .child(
                                    div()
                                        .text_xs()
                                        .font_family(cx.theme().mono_font_family.clone())
                                        .child(GH_REFRESH_COMMAND),
                                )
                                .into_any_element(),
                        ),
                        Some(
                            Button::new("signing-copy-gh-command")
                                .outline()
                                .small()
                                .label("Copy Command")
                                .on_click(|_, window, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                        GH_REFRESH_COMMAND.to_string(),
                                    ));
                                    window.push_notification(Notification::success("Copied"), cx);
                                })
                                .into_any_element(),
                        ),
                    ),
                    _ => (
                        Some(note("This sign-in can't manage signing keys.", muted)),
                        Some(device_sign_in(
                            "signing-sign-in-again",
                            "Sign In Again…",
                            profile.id.clone(),
                        )),
                    ),
                }
            }
            GitHubKeyState::Failed(message) => (
                Some(note(message.clone(), danger)),
                Some(
                    Button::new("signing-github-retry")
                        .outline()
                        .small()
                        .label("Retry")
                        .on_click(cx.listener(|this, _, _, cx| this.check_github(true, cx)))
                        .into_any_element(),
                ),
            ),
        };
        row("GitHub", description, control)
    }

    /// Warns when GitHub won't count the author email as the signer's.
    fn render_email_warning(
        &self,
        profile: &Profile,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let emails = self.emails.as_ref()?;
        let account = profile.github.as_ref()?;
        let email = profile.author_email.trim();
        if email.is_empty() || email_counts_on_github(email, emails, account) {
            return None;
        }
        let primary = emails
            .iter()
            .find(|known| known.primary && known.verified)
            .map(|known| known.email.clone());
        let warning = cx.theme().warning;
        let profile_id = profile.id.clone();
        Some(
            h_flex()
                .gap_2()
                .py_2()
                .child(
                    Icon::new(IconName::TriangleAlert)
                        .small()
                        .text_color(warning),
                )
                .child(div().flex_1().min_w_0().child(note(
                    format!(
                        "GitHub marks commits Verified only when their email is verified on {}; {email} isn't.",
                        account.login
                    ),
                    warning,
                )))
                .when_some(primary, |this, primary| {
                    this.child(
                        Button::new("signing-use-email")
                            .outline()
                            .small()
                            .label(format!("Use {primary}"))
                            .on_click(move |_, _, cx| {
                                let primary = primary.clone();
                                update_profile(&profile_id, cx, |profile| {
                                    profile.author_email = primary
                                })
                            }),
                    )
                })
                .into_any_element(),
        )
    }

    /// Warns when the OpenPGP key's user ids lack the author email.
    fn render_user_id_warning(
        &self,
        profile: &Profile,
        signing: &SigningConfig,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let key = self.selected_gpg_key(signing)?;
        let email = profile.author_email.trim().to_lowercase();
        if email.is_empty()
            || key
                .user_ids
                .iter()
                .any(|user_id| user_id.to_lowercase().contains(&email))
        {
            return None;
        }
        let warning = cx.theme().warning;
        Some(
            h_flex()
                .gap_2()
                .py_2()
                .child(
                    Icon::new(IconName::TriangleAlert)
                        .small()
                        .text_color(warning),
                )
                .child(div().flex_1().min_w_0().child(note(
                    format!(
                        "This key's user IDs don't include {}, so GitHub can't verify commits made with that email.",
                        profile.author_email.trim()
                    ),
                    warning,
                )))
                .into_any_element(),
        )
    }

    fn render_test(&self, profile: &Profile, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let (muted, success, danger) = (theme.muted_foreground, theme.success, theme.danger);
        let blocker = self.test_blocker(profile, cx);
        let running = self.test == TestState::Running;
        let description = match &self.test {
            TestState::Idle => Some(note(
                "Signs a throwaway commit with this key and checks the signature.",
                muted,
            )),
            TestState::Running => None,
            TestState::Passed(explanation) => {
                Some(note(format!("Signing works: {explanation}"), success))
            }
            TestState::Failed(summary, details) => {
                let details = details.clone();
                Some(
                    h_flex()
                        .gap_2()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(note(summary.clone(), danger)),
                        )
                        .child(
                            Button::new("signing-test-details")
                                .ghost()
                                .xsmall()
                                .label("Details")
                                .on_click(move |_, window, cx| {
                                    show_details("Test Signing".into(), details.clone(), window, cx)
                                }),
                        )
                        .into_any_element(),
                )
            }
        };
        let mut button = Button::new("signing-test")
            .outline()
            .small()
            .label(if running {
                "Testing…"
            } else {
                "Test Signing"
            })
            .loading(running)
            .disabled(running || blocker.is_some())
            .on_click(cx.listener(|this, _, _, cx| this.run_test(cx)));
        if let Some(blocker) = blocker {
            button = button.tooltip(blocker);
        }
        row("Test", description, Some(button.into_any_element()))
    }
}

impl Render for SigningSetup {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(profile) = self.profile(cx) else {
            return v_flex().id("signing-setup");
        };
        let signing = profile.signing.clone();
        let mut rows = vec![self.render_format(signing.as_ref(), cx)];
        match &signing {
            None => rows.extend(self.render_git_config(cx)),
            Some(signing) => {
                rows.extend(self.render_invalid_format(cx));
                rows.push(self.render_keys(signing, cx));
                rows.extend(self.render_switches(signing, cx));
                rows.push(self.render_github(&profile, cx));
                rows.extend(self.render_email_warning(&profile, cx));
                if signing.format == SigningFormat::OpenPgp {
                    rows.extend(self.render_user_id_warning(&profile, signing, cx));
                }
                rows.push(self.render_test(&profile, cx));
            }
        }
        let mut content = v_flex().id("signing-setup").w_full();
        for (index, row) in rows.into_iter().enumerate() {
            if index > 0 {
                content = content.child(Separator::horizontal());
            }
            content = content.child(row);
        }
        content
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn github_counts_verified_and_noreply_emails() {
        let account = GitHubAccount {
            login: "octo".into(),
            user_id: 7,
            name: None,
            avatar_url: String::new(),
            token_source: TokenSource::Keychain,
        };
        let emails = [
            Email {
                email: "octo@example.com".into(),
                primary: true,
                verified: true,
            },
            Email {
                email: "old@example.com".into(),
                primary: false,
                verified: false,
            },
        ];
        assert!(email_counts_on_github(
            "Octo@Example.com",
            &emails,
            &account
        ));
        assert!(email_counts_on_github(
            "7+octo@users.noreply.github.com",
            &emails,
            &account
        ));
        assert!(email_counts_on_github(
            "octo@users.noreply.github.com",
            &emails,
            &account
        ));
        assert!(!email_counts_on_github(
            "old@example.com",
            &emails,
            &account
        ));
    }

    #[test]
    fn generated_keys_get_a_free_name() {
        let directory = tempfile::tempdir().unwrap();
        assert_eq!(free_key_name(directory.path()), "id_ed25519_signing");
        std::fs::write(directory.path().join("id_ed25519_signing.pub"), "").unwrap();
        assert_eq!(free_key_name(directory.path()), "id_ed25519_signing_2");
        assert_eq!(
            ssh_key_error("id_ed25519_signing", directory.path(), "", "").as_deref(),
            Some("A key named id_ed25519_signing already exists.")
        );
        assert!(ssh_key_error("a/b", directory.path(), "", "").is_some());
        assert!(ssh_key_error("new", directory.path(), "one", "two").is_some());
        assert_eq!(ssh_key_error("new", directory.path(), "one", "one"), None);
    }
}
