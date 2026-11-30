//! The event catalog. Every prop is an enum, a number, a bucket, a version, a
//! sanitized code location, an AI provider's model id or a name the code
//! spells out as `&'static str`, so no event can carry a path, a name or
//! other text the user typed.

use std::{borrow::Cow, collections::BTreeMap, fmt};

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

use crate::panic::CodeLocation;

/// A name written in Ryft's source, such as an operation kind (`push`) or a
/// setting (`diff_layout`). Only `&'static str` builds one, so user text
/// can't end up in it; names read back from the queue are checked again.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Name(Cow<'static, str>);

impl Name {
    pub const fn new(name: &'static str) -> Name {
        Name(Cow::Borrowed(name))
    }

    /// A protocol token such as an AI provider's event type or error code,
    /// checked like a name from the queue. `None` unless it's snake_case.
    pub fn from_token(text: &str) -> Option<Name> {
        Name::is_valid(text).then(|| Name(Cow::Owned(text.to_owned())))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// snake_case: lowercase letters, digits and underscores.
    pub fn is_valid(text: &str) -> bool {
        (1..=48).contains(&text.len())
            && text.starts_with(|character: char| character.is_ascii_lowercase())
            && text.chars().all(|character| {
                character.is_ascii_lowercase() || character.is_ascii_digit() || character == '_'
            })
    }
}

impl Serialize for Name {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for Name {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        if Name::is_valid(&text) {
            Ok(Name(Cow::Owned(text)))
        } else {
            Err(de::Error::custom("not a telemetry name"))
        }
    }
}

/// An action's static name, such as `ryft::Fetch`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ActionName(Cow<'static, str>);

pub const ACTION_PREFIX: &str = "ryft::";

impl ActionName {
    /// `None` for actions outside Ryft's own `ryft::` namespace.
    pub fn new(name: &'static str) -> Option<ActionName> {
        ActionName::is_valid(name).then_some(ActionName(Cow::Borrowed(name)))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn is_valid(text: &str) -> bool {
        text.len() <= 64
            && text.strip_prefix(ACTION_PREFIX).is_some_and(|rest| {
                rest.starts_with(|character: char| character.is_ascii_uppercase())
                    && rest
                        .chars()
                        .all(|character| character.is_ascii_alphanumeric())
            })
    }
}

impl Serialize for ActionName {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for ActionName {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        if ActionName::is_valid(&text) {
            Ok(ActionName(Cow::Owned(text)))
        } else {
            Err(de::Error::custom("not a Ryft action name"))
        }
    }
}

/// A model id from the AI provider's catalog, such as `gpt-6.2-sol`. It comes
/// from the provider, not from text the user typed, and is checked anyway.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ModelName(String);

impl ModelName {
    /// `None` unless the id is lowercase letters, digits, `.`, `_` and `-`.
    pub fn new(text: &str) -> Option<ModelName> {
        ModelName::is_valid(text).then(|| ModelName(text.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn is_valid(text: &str) -> bool {
        (1..=64).contains(&text.len())
            && text.starts_with(|character: char| {
                character.is_ascii_lowercase() || character.is_ascii_digit()
            })
            && text.chars().all(|character| {
                character.is_ascii_lowercase()
                    || character.is_ascii_digit()
                    || matches!(character, '.' | '_' | '-')
            })
    }
}

impl Serialize for ModelName {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for ModelName {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        ModelName::new(&text).ok_or_else(|| de::Error::custom("not a model id"))
    }
}

/// A release version without pre-release or build text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Semver {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

impl Semver {
    pub const fn new(major: u64, minor: u64, patch: u64) -> Semver {
        Semver {
            major,
            minor,
            patch,
        }
    }

    /// Reads `1.2.3`, ignoring a leading `v` and anything after the patch
    /// number such as `-beta.1`.
    pub fn parse(text: &str) -> Option<Semver> {
        let core = text.trim().trim_start_matches('v');
        let core = core.split(['-', '+']).next()?;
        let mut parts = core.split('.');
        let major = parts.next()?.parse().ok()?;
        let minor = parts.next()?.parse().ok()?;
        let patch = parts.next()?.parse().ok()?;
        if parts.next().is_some() {
            return None;
        }
        Some(Semver::new(major, minor, patch))
    }
}

impl fmt::Display for Semver {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

impl Serialize for Semver {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Semver {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Semver::parse(&text).ok_or_else(|| de::Error::custom("not a version"))
    }
}

/// A count rounded to a range, so sizes don't single out a repository.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Bucket {
    #[serde(rename = "0")]
    Zero,
    #[serde(rename = "1")]
    One,
    #[serde(rename = "2-5")]
    UpTo5,
    #[serde(rename = "6-10")]
    UpTo10,
    #[serde(rename = "11-50")]
    UpTo50,
    #[serde(rename = "51-100")]
    UpTo100,
    #[serde(rename = "101-500")]
    UpTo500,
    #[serde(rename = "501-1000")]
    UpTo1000,
    #[serde(rename = "1001-5000")]
    UpTo5000,
    #[serde(rename = "5001-10000")]
    UpTo10000,
    #[serde(rename = "10001-50000")]
    UpTo50000,
    #[serde(rename = "50001-100000")]
    UpTo100000,
    #[serde(rename = "100001+")]
    Above100000,
}

impl Bucket {
    pub fn from_count(count: u64) -> Bucket {
        match count {
            0 => Bucket::Zero,
            1 => Bucket::One,
            2..=5 => Bucket::UpTo5,
            6..=10 => Bucket::UpTo10,
            11..=50 => Bucket::UpTo50,
            51..=100 => Bucket::UpTo100,
            101..=500 => Bucket::UpTo500,
            501..=1000 => Bucket::UpTo1000,
            1001..=5000 => Bucket::UpTo5000,
            5001..=10000 => Bucket::UpTo10000,
            10001..=50000 => Bucket::UpTo50000,
            50001..=100000 => Bucket::UpTo100000,
            _ => Bucket::Above100000,
        }
    }

    pub fn from_len(len: usize) -> Bucket {
        Bucket::from_count(u64::try_from(len).unwrap_or(u64::MAX))
    }

    pub const ALL: [&'static str; 13] = [
        "0",
        "1",
        "2-5",
        "6-10",
        "11-50",
        "51-100",
        "101-500",
        "501-1000",
        "1001-5000",
        "5001-10000",
        "10001-50000",
        "50001-100000",
        "100001+",
    ];
}

/// Where a repository's remote is hosted, as a category; the host itself is
/// never sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Hosting {
    Github,
    Gitlab,
    Bitbucket,
    AzureDevops,
    Codeberg,
    Other,
    None,
}

impl Hosting {
    /// Categorizes `https://host/…`, `ssh://user@host/…`, `user@host:path`
    /// and SSH aliases such as `github-work:owner/repo`, whose first label
    /// names the host.
    pub fn from_remote_url(url: &str) -> Hosting {
        let url = url.trim();
        if url.is_empty() {
            return Hosting::None;
        }
        let host = match url.split_once("://") {
            Some((_, rest)) => rest.split(['/', '?', '#']).next().unwrap_or_default(),
            None => match url.split_once(':') {
                // A local path such as `/srv/git/repo.git` or `C:\repos`.
                Some((before, _)) if !before.contains(['/', '\\']) && before.len() > 1 => before,
                _ => return Hosting::Other,
            },
        };
        let host = host.rsplit('@').next().unwrap_or_default();
        let host = host
            .split(':')
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        let matches = |domain: &str| {
            host == domain
                || host.ends_with(&format!(".{domain}"))
                || host.split(['.', '-', '_']).next() == domain.split('.').next()
        };
        if matches("github.com") {
            Hosting::Github
        } else if matches("gitlab.com") {
            Hosting::Gitlab
        } else if matches("bitbucket.org") {
            Hosting::Bitbucket
        } else if host == "dev.azure.com"
            || host.ends_with(".visualstudio.com")
            || host.ends_with("azure.com")
        {
            Hosting::AzureDevops
        } else if matches("codeberg.org") {
            Hosting::Codeberg
        } else {
            Hosting::Other
        }
    }
}

macro_rules! names {
    ($(#[$meta:meta])* $name:ident { $($variant:ident),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(rename_all = "snake_case")]
        pub enum $name {
            $($variant),+
        }
    };
}

names!(Launch {
    FirstRun,
    AfterUpdate,
    Normal
});
names!(Thread { Main, Background });
names!(
    /// Where a shown error came from.
    ErrorArea {
        OpenRepository,
        Clone,
        Github,
        Updater,
        Config,
        Account,
        ExternalTool,
        Signing,
    }
);
names!(OnboardingStep {
    Welcome,
    Git,
    Identity,
    Github,
    Keys,
    Appearance,
    Workflow,
    Start,
});
names!(OnboardingAction {
    Shown,
    Next,
    Back,
    Skip
});
names!(Trigger { User, Automatic });
names!(Outcome {
    Succeeded,
    Failed,
    Cancelled,
    Conflict,
    NeedsDecision,
});
names!(RepositorySource {
    Restored,
    Recent,
    OpenDialog,
    Clone,
    Init,
    CommandLine,
    Drop,
    Switcher,
});
names!(ActionSource {
    Keyboard,
    CommandPalette
});
names!(View {
    SettingsGeneral,
    SettingsAppearance,
    SettingsGit,
    SettingsProfiles,
    SettingsShortcuts,
    About,
    WhatsNew,
    Shortcuts,
    CommandPalette,
    RepositorySwitcher,
    CloneDialog,
    RepositorySettings,
    ProfileManager,
    Blame,
    FileHistory,
    CompareCommits,
    ImageDiff,
    ConflictEditor,
    InteractiveRebase,
    ActionsLogs,
    PullRequest,
    Issue,
    SigningSetup,
});
names!(SignInMethod {
    DeviceFlow,
    GhCli,
    Token
});
names!(ConflictChoice {
    Ours,
    Theirs,
    Both,
    Editor,
    ExternalTool,
});
names!(ExternalTool { Diff, Merge });
names!(UpdateTrigger { Automatic, Manual });
names!(UpdateResult {
    UpToDate,
    Available,
    Failed
});
names!(UpdateStage {
    Download,
    Verify,
    Install
});
names!(AiDraftKind {
    CommitMessage,
    PullRequest,
    CommitPlan
});

/// The default branch setting, reduced to the common choices.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DefaultBranch {
    Main,
    Master,
    Trunk,
    Develop,
    Other,
}

impl DefaultBranch {
    pub fn from_setting(name: &str) -> DefaultBranch {
        match name.trim() {
            "main" => DefaultBranch::Main,
            "master" => DefaultBranch::Master,
            "trunk" => DefaultBranch::Trunk,
            "develop" => DefaultBranch::Develop,
            _ => DefaultBranch::Other,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            DefaultBranch::Main => "main",
            DefaultBranch::Master => "master",
            DefaultBranch::Trunk => "trunk",
            DefaultBranch::Develop => "develop",
            DefaultBranch::Other => "other",
        }
    }
}

/// The terminal Open in Terminal starts, from a fixed list.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalApp {
    /// The platform's default.
    None,
    Terminal,
    Iterm,
    Ghostty,
    Warp,
    Wezterm,
    Alacritty,
    Kitty,
    Hyper,
    WindowsTerminal,
    Powershell,
    GnomeTerminal,
    Konsole,
    Other,
}

impl TerminalApp {
    pub fn from_setting(app: Option<&str>) -> TerminalApp {
        let Some(app) = app.map(str::trim).filter(|app| !app.is_empty()) else {
            return TerminalApp::None;
        };
        let name = app
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(app)
            .trim_end_matches(".app")
            .trim_end_matches(".exe")
            .to_ascii_lowercase()
            .replace([' ', '-', '_', '.'], "");
        match name.as_str() {
            "terminal" => TerminalApp::Terminal,
            "iterm" | "iterm2" => TerminalApp::Iterm,
            "ghostty" => TerminalApp::Ghostty,
            "warp" => TerminalApp::Warp,
            "wezterm" | "weztermgui" => TerminalApp::Wezterm,
            "alacritty" => TerminalApp::Alacritty,
            "kitty" => TerminalApp::Kitty,
            "hyper" => TerminalApp::Hyper,
            "windowsterminal" | "wt" => TerminalApp::WindowsTerminal,
            "powershell" | "pwsh" => TerminalApp::Powershell,
            "gnometerminal" => TerminalApp::GnomeTerminal,
            "konsole" => TerminalApp::Konsole,
            _ => TerminalApp::Other,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            TerminalApp::None => "none",
            TerminalApp::Terminal => "terminal",
            TerminalApp::Iterm => "iterm",
            TerminalApp::Ghostty => "ghostty",
            TerminalApp::Warp => "warp",
            TerminalApp::Wezterm => "wezterm",
            TerminalApp::Alacritty => "alacritty",
            TerminalApp::Kitty => "kitty",
            TerminalApp::Hyper => "hyper",
            TerminalApp::WindowsTerminal => "windows_terminal",
            TerminalApp::Powershell => "powershell",
            TerminalApp::GnomeTerminal => "gnome_terminal",
            TerminalApp::Konsole => "konsole",
            TerminalApp::Other => "other",
        }
    }
}

/// A changed setting's new value; settings holding free text report a
/// fixed category or `custom`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SettingValue {
    Bool(bool),
    Number(f64),
    Name(Name),
}

/// How many entries of each kind an interactive rebase's plan had.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RebaseTodo {
    pub pick: u32,
    pub reword: u32,
    pub squash: u32,
    pub fixup: u32,
    pub drop: u32,
}

/// One telemetry event. The variant is the event's `name` on the wire and
/// its fields are the `props`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "name", content = "props", rename_all = "snake_case")]
pub enum Event {
    AppStarted {
        launch: Launch,
        startup_ms: u64,
        restored_tabs: Bucket,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        previous_version: Option<Semver>,
    },
    Heartbeat {
        foreground_s: u32,
    },
    SessionEnded {
        duration_s: u64,
        foreground_s: u64,
        repositories_shown: u32,
        commits_selected: u32,
        diffs_opened: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        diff_load_p50_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        diff_load_p95_ms: Option<u64>,
        /// Highlighter language ids, at most 20.
        #[serde(default)]
        languages: BTreeMap<Name, u32>,
    },
    /// Sent with the previous session's id.
    UncleanExit {},
    Panic {
        location: CodeLocation,
        thread: Thread,
    },
    ErrorLogged {
        location: CodeLocation,
        count: u32,
    },
    ErrorShown {
        area: ErrorArea,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error_kind: Option<Name>,
    },
    OnboardingStep {
        step: OnboardingStep,
        action: OnboardingAction,
    },
    OnboardingFinished {
        duration_s: u64,
    },
    SettingsSnapshot(Box<SettingsSnapshot>),
    SettingChanged {
        setting: Name,
        value: SettingValue,
    },
    RepositoryOpened(Box<RepositoryOpened>),
    RepositoryInitialized {},
    CloneFinished {
        outcome: Outcome,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error_kind: Option<Name>,
        duration_ms: u64,
        hosting: Hosting,
        from_github_list: bool,
    },
    OperationFinished(Box<OperationFinished>),
    ActionInvoked {
        action: ActionName,
        source: ActionSource,
    },
    ViewOpened {
        view: View,
    },
    GithubSignIn {
        method: SignInMethod,
        outcome: Outcome,
    },
    GithubSignedOut {},
    AiDraftFinished(Box<AiDraftFinished>),
    AiDraftResolved {
        kind: AiDraftKind,
        used: bool,
    },
    ChatgptSignIn {
        outcome: Outcome,
    },
    ChatgptSignedOut {},
    ConflictChoice {
        choice: ConflictChoice,
    },
    ExternalToolLaunched {
        tool: ExternalTool,
        outcome: Outcome,
    },
    UpdateChecked {
        trigger: UpdateTrigger,
        result: UpdateResult,
    },
    UpdateDownloaded {
        outcome: Outcome,
        duration_ms: u64,
    },
    UpdateRestarted {},
    UpdateFailed {
        stage: UpdateStage,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SettingsSnapshot {
    pub appearance: Name,
    pub ui_font_size: f32,
    pub diff_layout: Name,
    pub diff_wrap: bool,
    pub diff_ignore_whitespace: bool,
    pub diff_inline_highlight: Name,
    pub show_remote_branches: bool,
    pub fetch_on_open: bool,
    pub auto_fetch_minutes: u32,
    pub pull_mode: Name,
    pub default_branch_name: DefaultBranch,
    pub check_for_updates: bool,
    pub custom_git_executable: bool,
    pub terminal_app: TerminalApp,
    pub profiles: Bucket,
    pub profiles_signing_ssh: u32,
    pub profiles_signing_openpgp: u32,
    pub profiles_with_ssh_key: u32,
    pub github_accounts: u32,
    pub github_methods: Vec<SignInMethod>,
    pub open_tabs: Bucket,
    pub recent_repositories: Bucket,
    pub displays: u32,
    pub display_scale: f32,
    pub git_lfs: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RepositoryOpened {
    pub source: RepositorySource,
    pub commits: Bucket,
    pub local_branches: Bucket,
    pub remote_branches: Bucket,
    pub tags: Bucket,
    pub stashes: Bucket,
    pub changed_files: Bucket,
    pub remotes: u32,
    pub hosting: Hosting,
    pub lfs: bool,
    pub submodules: u32,
    pub linked_worktree: bool,
    pub snapshot_ms: u64,
    pub history_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OperationFinished {
    /// `Operation::telemetry_kind` in `ryft_git`.
    pub kind: Name,
    pub trigger: Trigger,
    pub outcome: Outcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<Name>,
    pub duration_ms: u64,
    pub files: Bucket,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pull_strategy: Option<Name>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub amend: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub set_upstream: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_untracked: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_mode: Option<Name>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patch_kind: Option<Name>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sequence: Option<Name>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rebase_todo: Option<RebaseTodo>,
}

impl OperationFinished {
    /// An operation without any of the optional details.
    pub fn new(
        kind: Name,
        trigger: Trigger,
        outcome: Outcome,
        error_kind: Option<Name>,
        duration_ms: u64,
        files: Bucket,
    ) -> OperationFinished {
        OperationFinished {
            kind,
            trigger,
            outcome,
            error_kind,
            duration_ms,
            files,
            pull_strategy: None,
            amend: None,
            set_upstream: None,
            include_untracked: None,
            reset_mode: None,
            patch_kind: None,
            sequence: None,
            signed: None,
            rebase_todo: None,
        }
    }
}

/// Never the changes sent, the prompt or the draft. A failed request also
/// reports the shape of the reply: protocol tokens and counts, no text.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AiDraftFinished {
    pub kind: AiDraftKind,
    pub outcome: Outcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<Name>,
    pub duration_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelName>,
    /// Which of Ryft's checks refused the reply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check: Option<Name>,
    /// `sse`, `json`, `other` or `none`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_type: Option<Name>,
    /// Stream event types in the order first seen, at most 24.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub event_types: Vec<Name>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub events: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_code: Option<Name>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incomplete_reason: Option<Name>,
}

impl AiDraftFinished {
    /// A draft without any of the failure details.
    pub fn new(
        kind: AiDraftKind,
        outcome: Outcome,
        error_kind: Option<Name>,
        duration_ms: u64,
        model: Option<ModelName>,
    ) -> AiDraftFinished {
        AiDraftFinished {
            kind,
            outcome,
            error_kind,
            duration_ms,
            model,
            check: None,
            content_type: None,
            event_types: Vec::new(),
            events: None,
            bytes: None,
            provider_code: None,
            incomplete_reason: None,
        }
    }
}

/// How many languages `session_ended` lists; the rest are dropped.
pub const MAX_LANGUAGES: usize = 20;

impl Event {
    pub fn name(&self) -> &'static str {
        match self {
            Event::AppStarted { .. } => "app_started",
            Event::Heartbeat { .. } => "heartbeat",
            Event::SessionEnded { .. } => "session_ended",
            Event::UncleanExit {} => "unclean_exit",
            Event::Panic { .. } => "panic",
            Event::ErrorLogged { .. } => "error_logged",
            Event::ErrorShown { .. } => "error_shown",
            Event::OnboardingStep { .. } => "onboarding_step",
            Event::OnboardingFinished { .. } => "onboarding_finished",
            Event::SettingsSnapshot(_) => "settings_snapshot",
            Event::SettingChanged { .. } => "setting_changed",
            Event::RepositoryOpened(_) => "repository_opened",
            Event::RepositoryInitialized {} => "repository_initialized",
            Event::CloneFinished { .. } => "clone_finished",
            Event::OperationFinished(_) => "operation_finished",
            Event::ActionInvoked { .. } => "action_invoked",
            Event::ViewOpened { .. } => "view_opened",
            Event::GithubSignIn { .. } => "github_sign_in",
            Event::GithubSignedOut {} => "github_signed_out",
            Event::AiDraftFinished(_) => "ai_draft_finished",
            Event::AiDraftResolved { .. } => "ai_draft_resolved",
            Event::ChatgptSignIn { .. } => "chatgpt_sign_in",
            Event::ChatgptSignedOut {} => "chatgpt_signed_out",
            Event::ConflictChoice { .. } => "conflict_choice",
            Event::ExternalToolLaunched { .. } => "external_tool_launched",
            Event::UpdateChecked { .. } => "update_checked",
            Event::UpdateDownloaded { .. } => "update_downloaded",
            Event::UpdateRestarted {} => "update_restarted",
            Event::UpdateFailed { .. } => "update_failed",
        }
    }

    /// One example of every event, with every optional prop set in at least
    /// one of them; the website's tests accept exactly these.
    pub fn samples() -> Vec<Event> {
        let mut operation = OperationFinished::new(
            Name::new("push"),
            Trigger::User,
            Outcome::Failed,
            Some(Name::new("rejected")),
            1840,
            Bucket::Zero,
        );
        operation.set_upstream = Some(true);
        let mut commit = OperationFinished::new(
            Name::new("commit"),
            Trigger::User,
            Outcome::Succeeded,
            None,
            212,
            Bucket::UpTo5,
        );
        commit.amend = Some(false);
        commit.signed = Some(true);
        let mut pull = OperationFinished::new(
            Name::new("pull"),
            Trigger::Automatic,
            Outcome::Conflict,
            Some(Name::new("conflict")),
            950,
            Bucket::Zero,
        );
        pull.pull_strategy = Some(Name::new("rebase"));
        let mut stash = OperationFinished::new(
            Name::new("stash_push"),
            Trigger::User,
            Outcome::Succeeded,
            None,
            120,
            Bucket::UpTo50,
        );
        stash.include_untracked = Some(true);
        let mut reset = OperationFinished::new(
            Name::new("reset"),
            Trigger::User,
            Outcome::NeedsDecision,
            None,
            40,
            Bucket::Zero,
        );
        reset.reset_mode = Some(Name::new("hard"));
        let mut patch = OperationFinished::new(
            Name::new("apply_patch"),
            Trigger::User,
            Outcome::Succeeded,
            None,
            18,
            Bucket::One,
        );
        patch.patch_kind = Some(Name::new("stage"));
        let mut abort = OperationFinished::new(
            Name::new("abort"),
            Trigger::User,
            Outcome::Cancelled,
            Some(Name::new("cancelled")),
            75,
            Bucket::Zero,
        );
        abort.sequence = Some(Name::new("cherry_pick"));
        let mut rebase = OperationFinished::new(
            Name::new("interactive_rebase"),
            Trigger::User,
            Outcome::Succeeded,
            None,
            2400,
            Bucket::Zero,
        );
        rebase.rebase_todo = Some(RebaseTodo {
            pick: 4,
            reword: 1,
            squash: 1,
            fixup: 2,
            drop: 1,
        });
        let compose = OperationFinished::new(
            Name::new("compose_commits"),
            Trigger::User,
            Outcome::Succeeded,
            None,
            3100,
            Bucket::Zero,
        );
        let mut operations: Vec<Event> = [
            operation, commit, pull, stash, reset, patch, abort, rebase, compose,
        ]
        .into_iter()
        .map(|operation| Event::OperationFinished(Box::new(operation)))
        .collect();
        let mut samples = vec![
            Event::AppStarted {
                launch: Launch::AfterUpdate,
                startup_ms: 640,
                restored_tabs: Bucket::UpTo5,
                previous_version: Some(Semver::new(0, 1, 6)),
            },
            Event::AppStarted {
                launch: Launch::FirstRun,
                startup_ms: 812,
                restored_tabs: Bucket::Zero,
                previous_version: None,
            },
            Event::Heartbeat { foreground_s: 540 },
            Event::SessionEnded {
                duration_s: 3720,
                foreground_s: 2280,
                repositories_shown: 3,
                commits_selected: 41,
                diffs_opened: 27,
                diff_load_p50_ms: Some(12),
                diff_load_p95_ms: Some(88),
                languages: BTreeMap::from([(Name::new("rust"), 19), (Name::new("toml"), 3)]),
            },
            Event::UncleanExit {},
            Event::Panic {
                location: CodeLocation::from_static("ryft/src/workspace.rs:1204"),
                thread: Thread::Main,
            },
            Event::ErrorLogged {
                location: CodeLocation::from_static("ryft/src/repository.rs:388"),
                count: 2,
            },
            Event::ErrorShown {
                area: ErrorArea::OpenRepository,
                error_kind: Some(Name::new("not_a_repository")),
            },
            Event::ErrorShown {
                area: ErrorArea::Config,
                error_kind: None,
            },
            Event::OnboardingStep {
                step: OnboardingStep::Workflow,
                action: OnboardingAction::Shown,
            },
            Event::OnboardingFinished { duration_s: 95 },
            Event::SettingsSnapshot(Box::new(SettingsSnapshot {
                appearance: Name::new("system"),
                ui_font_size: 13.0,
                diff_layout: Name::new("split"),
                diff_wrap: false,
                diff_ignore_whitespace: false,
                diff_inline_highlight: Name::new("words"),
                show_remote_branches: true,
                fetch_on_open: false,
                auto_fetch_minutes: 0,
                pull_mode: Name::new("fast_forward_if_possible"),
                default_branch_name: DefaultBranch::Main,
                check_for_updates: true,
                custom_git_executable: false,
                terminal_app: TerminalApp::Ghostty,
                profiles: Bucket::UpTo5,
                profiles_signing_ssh: 1,
                profiles_signing_openpgp: 0,
                profiles_with_ssh_key: 1,
                github_accounts: 1,
                github_methods: vec![SignInMethod::DeviceFlow, SignInMethod::GhCli],
                open_tabs: Bucket::UpTo5,
                recent_repositories: Bucket::UpTo10,
                displays: 2,
                display_scale: 2.0,
                git_lfs: true,
            })),
            Event::SettingChanged {
                setting: Name::new("diff_layout"),
                value: SettingValue::Name(Name::new("unified")),
            },
            Event::SettingChanged {
                setting: Name::new("diff_wrap"),
                value: SettingValue::Bool(true),
            },
            Event::SettingChanged {
                setting: Name::new("ui_font_size"),
                value: SettingValue::Number(14.0),
            },
            Event::SettingChanged {
                setting: Name::new("ai_drafts"),
                value: SettingValue::Bool(true),
            },
            Event::RepositoryOpened(Box::new(RepositoryOpened {
                source: RepositorySource::Recent,
                commits: Bucket::UpTo5000,
                local_branches: Bucket::UpTo10,
                remote_branches: Bucket::UpTo50,
                tags: Bucket::UpTo100,
                stashes: Bucket::One,
                changed_files: Bucket::UpTo5,
                remotes: 1,
                hosting: Hosting::Github,
                lfs: false,
                submodules: 0,
                linked_worktree: false,
                snapshot_ms: 34,
                history_ms: 120,
            })),
            Event::RepositoryInitialized {},
            Event::CloneFinished {
                outcome: Outcome::Failed,
                error_kind: Some(Name::new("authentication")),
                duration_ms: 3400,
                hosting: Hosting::Gitlab,
                from_github_list: false,
            },
            Event::CloneFinished {
                outcome: Outcome::Succeeded,
                error_kind: None,
                duration_ms: 5100,
                hosting: Hosting::Github,
                from_github_list: true,
            },
        ];
        samples.append(&mut operations);
        samples.extend([
            Event::ActionInvoked {
                action: ActionName(Cow::Borrowed("ryft::Fetch")),
                source: ActionSource::Keyboard,
            },
            Event::ViewOpened {
                view: View::SettingsGeneral,
            },
            Event::GithubSignIn {
                method: SignInMethod::DeviceFlow,
                outcome: Outcome::Succeeded,
            },
            Event::GithubSignedOut {},
            Event::AiDraftFinished(Box::new(AiDraftFinished::new(
                AiDraftKind::CommitMessage,
                Outcome::Succeeded,
                None,
                4200,
                ModelName::new("gpt-6.2-sol"),
            ))),
            Event::AiDraftFinished(Box::new(AiDraftFinished {
                check: Some(Name::new("stream_ended")),
                content_type: Some(Name::new("none")),
                event_types: vec![
                    Name::new("response_created"),
                    Name::new("response_in_progress"),
                ],
                events: Some(2),
                bytes: Some(1840),
                incomplete_reason: Some(Name::new("max_output_tokens")),
                ..AiDraftFinished::new(
                    AiDraftKind::CommitPlan,
                    Outcome::Failed,
                    Some(Name::new("incomplete")),
                    300_000,
                    ModelName::new("gpt-6.2-sol"),
                )
            })),
            Event::AiDraftFinished(Box::new(AiDraftFinished {
                content_type: Some(Name::new("json")),
                bytes: Some(220),
                provider_code: Some(Name::new("context_length_exceeded")),
                ..AiDraftFinished::new(
                    AiDraftKind::PullRequest,
                    Outcome::Failed,
                    Some(Name::new("rejected")),
                    900,
                    ModelName::new("gpt-6.2-sol"),
                )
            })),
            Event::AiDraftResolved {
                kind: AiDraftKind::PullRequest,
                used: true,
            },
            Event::ChatgptSignIn {
                outcome: Outcome::Succeeded,
            },
            Event::ChatgptSignedOut {},
            Event::ConflictChoice {
                choice: ConflictChoice::Theirs,
            },
            Event::ExternalToolLaunched {
                tool: ExternalTool::Merge,
                outcome: Outcome::Succeeded,
            },
            Event::UpdateChecked {
                trigger: UpdateTrigger::Automatic,
                result: UpdateResult::Available,
            },
            Event::UpdateDownloaded {
                outcome: Outcome::Succeeded,
                duration_ms: 18000,
            },
            Event::UpdateRestarted {},
            Event::UpdateFailed {
                stage: UpdateStage::Verify,
            },
        ]);
        samples
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buckets_have_inclusive_bounds() {
        let cases = [
            (0, "0"),
            (1, "1"),
            (2, "2-5"),
            (5, "2-5"),
            (6, "6-10"),
            (10, "6-10"),
            (11, "11-50"),
            (50, "11-50"),
            (51, "51-100"),
            (100, "51-100"),
            (101, "101-500"),
            (500, "101-500"),
            (501, "501-1000"),
            (1000, "501-1000"),
            (1001, "1001-5000"),
            (5000, "1001-5000"),
            (5001, "5001-10000"),
            (10000, "5001-10000"),
            (10001, "10001-50000"),
            (50000, "10001-50000"),
            (50001, "50001-100000"),
            (100000, "50001-100000"),
            (100001, "100001+"),
            (u64::MAX, "100001+"),
        ];
        for (count, label) in cases {
            assert_eq!(
                serde_json::to_value(Bucket::from_count(count)).unwrap(),
                serde_json::Value::String(label.to_string()),
                "{count}"
            );
        }
    }

    #[test]
    fn hosting_is_a_category_of_the_remote() {
        let cases = [
            ("https://github.com/sympact06/Ryft.git", Hosting::Github),
            ("git@github.com:sympact06/Ryft.git", Hosting::Github),
            (
                "ssh://git@github.com:22/sympact06/Ryft.git",
                Hosting::Github,
            ),
            ("github-work:company/app.git", Hosting::Github),
            ("https://gitlab.com/group/app.git", Hosting::Gitlab),
            ("git@gitlab.example.com:group/app.git", Hosting::Gitlab),
            ("git@bitbucket.org:team/app.git", Hosting::Bitbucket),
            (
                "https://dev.azure.com/org/project/_git/app",
                Hosting::AzureDevops,
            ),
            (
                "org@vs-ssh.visualstudio.com:v3/org/project/app",
                Hosting::AzureDevops,
            ),
            ("https://codeberg.org/someone/app.git", Hosting::Codeberg),
            ("https://git.example.com/app.git", Hosting::Other),
            ("/srv/git/app.git", Hosting::Other),
            ("C:\\repos\\app", Hosting::Other),
            ("", Hosting::None),
        ];
        for (url, hosting) in cases {
            assert_eq!(Hosting::from_remote_url(url), hosting, "{url}");
        }
    }

    #[test]
    fn versions_drop_pre_release_text() {
        assert_eq!(Semver::parse("v0.1.7"), Some(Semver::new(0, 1, 7)));
        assert_eq!(Semver::parse("1.2.3-beta.1"), Some(Semver::new(1, 2, 3)));
        assert_eq!(Semver::parse("1.2"), None);
        assert_eq!(Semver::parse("main"), None);
    }

    #[test]
    fn names_from_the_queue_are_checked() {
        assert!(serde_json::from_str::<Name>("\"push\"").is_ok());
        assert!(serde_json::from_str::<Name>("\"/Users/ada\"").is_err());
        assert!(serde_json::from_str::<ActionName>("\"ryft::Fetch\"").is_ok());
        assert!(serde_json::from_str::<ActionName>("\"editor::Copy\"").is_err());
        assert_eq!(ActionName::new("gpui_kit::Copy"), None);
        assert!(serde_json::from_str::<ModelName>("\"gpt-6.2-sol\"").is_ok());
        assert!(serde_json::from_str::<ModelName>("\"Ada Lovelace\"").is_err());
    }

    #[test]
    fn terminal_apps_are_reduced_to_the_list() {
        assert_eq!(TerminalApp::from_setting(None), TerminalApp::None);
        assert_eq!(
            TerminalApp::from_setting(Some("/Applications/iTerm.app")),
            TerminalApp::Iterm
        );
        assert_eq!(
            TerminalApp::from_setting(Some("my-secret-term")),
            TerminalApp::Other
        );
    }

    #[test]
    fn every_event_round_trips_through_the_queue_format() {
        for event in Event::samples() {
            let text = serde_json::to_string(&event).unwrap();
            assert_eq!(
                serde_json::from_str::<Event>(&text).unwrap(),
                event,
                "{text}"
            );
        }
    }
}
