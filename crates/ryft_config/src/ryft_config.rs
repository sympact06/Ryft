mod secrets;

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt, fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize, de::DeserializeOwned};

#[cfg(windows)]
pub use secrets::WindowsProtectedSecretStore;
pub use secrets::{
    CachedSecretStore, KeyringSecretStore, MemorySecretStore, SecretKey, SecretStore,
};

pub const MAX_RECENT_REPOSITORIES: usize = 20;

const SETTINGS_FILE: &str = "settings.toml";
const PROFILES_FILE: &str = "profiles.toml";
const STATE_FILE: &str = "state.toml";

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("Couldn't access Ryft's configuration: {0}")]
    Io(#[from] io::Error),
    #[error("Couldn't serialize Ryft's configuration: {0}")]
    Serialize(#[from] toml::ser::Error),
    #[error("This system has no configuration directory for Ryft")]
    NoConfigDirectory,
    #[error("Keychain error: {0}")]
    Keychain(String),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Profile {
    pub id: String,
    pub name: String,
    pub color: u8,
    pub author_name: String,
    pub author_email: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ssh_key_path: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signing: Option<SigningConfig>,
    pub https_accounts: Vec<HttpsAccount>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clone_directory: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub github: Option<GitHubAccount>,
    #[serde(default)]
    pub ai: AiProfileSettings,
}

impl Default for Profile {
    fn default() -> Self {
        Self {
            id: new_profile_id(),
            name: String::new(),
            color: 0,
            author_name: String::new(),
            author_email: String::new(),
            ssh_key_path: None,
            signing: None,
            https_accounts: Vec::new(),
            clone_directory: None,
            github: None,
            ai: AiProfileSettings::default(),
        }
    }
}

impl Profile {
    pub fn has_identity(&self) -> bool {
        !self.author_name.trim().is_empty() && !self.author_email.trim().is_empty()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AiProfileSettings {
    pub enabled: bool,
    pub chatgpt_registrations: Vec<String>,
    pub active_chatgpt_registration: Option<String>,
    pub chatgpt_model: Option<String>,
}

pub fn new_profile_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SigningConfig {
    pub format: SigningFormat,
    /// A key path, literal SSH key or OpenPGP key id; empty until one is chosen.
    pub key: String,
    pub sign_commits: bool,
    /// Sign annotated tags created in Ryft.
    #[serde(default = "default_true")]
    pub sign_tags: bool,
}

fn default_true() -> bool {
    true
}

impl SigningConfig {
    pub fn has_key(&self) -> bool {
        !self.key.trim().is_empty()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SigningFormat {
    OpenPgp,
    Ssh,
}

impl SigningFormat {
    pub fn git_value(self) -> &'static str {
        match self {
            SigningFormat::OpenPgp => "openpgp",
            SigningFormat::Ssh => "ssh",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HttpsAccount {
    pub host: String,
    pub username: String,
}

/// The GitHub account a profile is signed in to. Its token lives in the
/// keychain under the `github.com` HTTPS account of the same login, unless it
/// comes from the GitHub CLI.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitHubAccount {
    pub login: String,
    pub user_id: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub avatar_url: String,
    #[serde(default, skip_serializing_if = "TokenSource::is_keychain")]
    pub token_source: TokenSource,
}

/// Where a GitHub account's token comes from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TokenSource {
    /// Ryft's keychain, with a refresh token when the token expires.
    #[default]
    Keychain,
    /// `gh auth token`, read on every use because `gh` replaces its tokens.
    GithubCli,
}

impl TokenSource {
    fn is_keychain(&self) -> bool {
        *self == TokenSource::Keychain
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProfilesFile {
    pub version: u32,
    pub profiles: Vec<Profile>,
}

impl Default for ProfilesFile {
    fn default() -> Self {
        Self {
            version: 1,
            profiles: Vec::new(),
        }
    }
}

impl ProfilesFile {
    pub fn find(&self, id: &str) -> Option<&Profile> {
        self.profiles.iter().find(|profile| profile.id == id)
    }

    pub fn find_mut(&mut self, id: &str) -> Option<&mut Profile> {
        self.profiles.iter_mut().find(|profile| profile.id == id)
    }

    /// Falls back to the first profile when the stored id is missing or stale.
    pub fn active<'a>(&'a self, state: &AppState) -> Option<&'a Profile> {
        state
            .active_profile_id
            .as_deref()
            .and_then(|id| self.find(id))
            .or_else(|| self.profiles.first())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppState {
    pub version: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_profile_id: Option<String>,
    pub recent_repositories: BTreeMap<String, Vec<RecentRepository>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sidebar_width: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail_width: Option<f32>,
    pub dismissed_identity_banners: BTreeSet<String>,
    pub onboarding_completed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window_placement: Option<WindowPlacement>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ryft_account: Option<RyftAccount>,
    /// The repositories each profile has open in tabs, by profile id,
    /// restored at launch and when switching to the profile.
    pub open_tabs: BTreeMap<String, OpenTabs>,
    /// The Ryft version whose What's New the user has seen; when the
    /// running version differs, What's New opens at launch.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_seen_version: Option<String>,
    /// The random id telemetry batches carry; unrelated to any account or
    /// hardware, removed when telemetry is turned off.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub telemetry_id: Option<String>,
    /// Whether the user has seen that Ryft shares usage data; nothing is
    /// sent before that.
    pub telemetry_notice_seen: bool,
    pub chatgpt_plan_notice_seen: bool,
    /// The profile the `ryft` command commits and pushes with in a
    /// worktree, by worktree path, chosen with "Always use this profile".
    pub repository_profiles: BTreeMap<String, String>,
}

/// One profile's tabs.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct OpenTabs {
    /// In tab order.
    pub repositories: Vec<PathBuf>,
    /// The shown tab; `None` while the welcome screen shows.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active: Option<PathBuf>,
}

impl Default for AppState {
    fn default() -> Self {
        Self {
            version: 1,
            active_profile_id: None,
            recent_repositories: BTreeMap::new(),
            sidebar_width: None,
            detail_width: None,
            dismissed_identity_banners: BTreeSet::new(),
            onboarding_completed: false,
            window_placement: None,
            ryft_account: None,
            open_tabs: BTreeMap::new(),
            last_seen_version: None,
            telemetry_id: None,
            telemetry_notice_seen: false,
            chatgpt_plan_notice_seen: false,
            repository_profiles: BTreeMap::new(),
        }
    }
}

/// The main window's last frame, restored on the next launch.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct WindowPlacement {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub maximized: bool,
}

/// The Ryft account this computer is signed in with.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RyftAccount {
    pub id: u64,
    pub name: String,
    pub login: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar_url: Option<String>,
    /// Unix seconds of the last time the website confirmed the invite.
    pub verified_at: i64,
}

impl AppState {
    pub fn recent_for(&self, profile_id: &str) -> &[RecentRepository] {
        self.recent_repositories
            .get(profile_id)
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    pub fn push_recent(&mut self, profile_id: &str, path: PathBuf, last_opened: i64) {
        let recents = self
            .recent_repositories
            .entry(profile_id.to_string())
            .or_default();
        recents.retain(|recent| recent.path != path);
        recents.insert(0, RecentRepository { path, last_opened });
        recents.truncate(MAX_RECENT_REPOSITORIES);
    }

    pub fn remove_recent(&mut self, profile_id: &str, path: &Path) {
        if let Some(recents) = self.recent_repositories.get_mut(profile_id) {
            recents.retain(|recent| recent.path != path);
        }
    }

    pub fn banner_key(workdir: &Path, profile_id: &str) -> String {
        format!("{}::{}", workdir.display(), profile_id)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RecentRepository {
    pub path: PathBuf,
    pub last_opened: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub version: u32,
    pub appearance: Appearance,
    pub ui_font_size: f32,
    pub diff_layout: DiffLayout,
    pub diff_wrap: bool,
    pub diff_ignore_whitespace: bool,
    pub diff_inline_highlight: DiffInlineHighlight,
    pub show_remote_branches: bool,
    pub fetch_on_open: bool,
    pub auto_fetch_minutes: u32,
    pub pull_mode: PullMode,
    pub default_branch_name: String,
    /// How repositories created with New Repository name their objects.
    pub new_repository_hash: HashAlgorithm,
    pub check_for_updates: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub git_executable: Option<PathBuf>,
    /// The app (macOS) or program Open in Terminal starts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub terminal_app: Option<String>,
    /// Share anonymous usage data with the Ryft website.
    pub telemetry: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chatgpt_host_id: Option<String>,
    /// Coding agents may ask Ryft to commit and push with the `ryft`
    /// command, after the user approves each request.
    pub allow_agents: bool,
    /// Agents' commits and pushes run without asking, except force pushes
    /// and repositories whose profile isn't certain. Only counts while
    /// `allow_agents` is on.
    pub auto_allow_agents: bool,
    /// Ask in Ryft before commits and pushes typed in a terminal too.
    pub ask_terminal_commands: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            version: 1,
            appearance: Appearance::Dark,
            ui_font_size: 13.0,
            diff_layout: DiffLayout::Split,
            diff_wrap: false,
            diff_ignore_whitespace: false,
            diff_inline_highlight: DiffInlineHighlight::Words,
            show_remote_branches: true,
            fetch_on_open: false,
            auto_fetch_minutes: 0,
            pull_mode: PullMode::FastForwardIfPossible,
            default_branch_name: "main".to_string(),
            new_repository_hash: HashAlgorithm::Sha1,
            check_for_updates: true,
            git_executable: None,
            terminal_app: None,
            telemetry: true,
            chatgpt_host_id: None,
            allow_agents: false,
            auto_allow_agents: false,
            ask_terminal_commands: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Appearance {
    Dark,
    Light,
    System,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DiffLayout {
    Unified,
    Split,
}

/// How changes within a changed line are highlighted in diffs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DiffInlineHighlight {
    Words,
    Characters,
    Off,
}

/// A repository's object format. SHA-1 stays the default while most hosts
/// and tools only support it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HashAlgorithm {
    Sha1,
    Sha256,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PullMode {
    FastForwardIfPossible,
    FastForwardOnly,
    Rebase,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadWarning {
    pub file: PathBuf,
    pub backup: PathBuf,
    pub message: String,
}

impl fmt::Display for LoadWarning {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{} couldn't be read ({}). Ryft started with defaults and kept the old file as {}.",
            self.file.display(),
            self.message,
            self.backup.display()
        )
    }
}

#[derive(Debug)]
pub struct Loaded<T> {
    pub value: T,
    pub warning: Option<LoadWarning>,
}

#[derive(Clone, Debug)]
pub struct ConfigStore {
    directory: PathBuf,
    pending: Arc<Mutex<BTreeMap<&'static str, String>>>,
    write_lock: Arc<Mutex<()>>,
}

impl ConfigStore {
    pub fn open_default() -> Result<ConfigStore, ConfigError> {
        if let Some(directory) = std::env::var_os("RYFT_CONFIG_DIR").filter(|dir| !dir.is_empty()) {
            return Ok(ConfigStore::at(PathBuf::from(directory)));
        }
        let directories = directories::ProjectDirs::from("dev", "Ryft", "Ryft")
            .ok_or(ConfigError::NoConfigDirectory)?;
        Ok(ConfigStore::at(directories.config_dir().to_path_buf()))
    }

    pub fn at(directory: PathBuf) -> ConfigStore {
        ConfigStore {
            directory,
            pending: Arc::default(),
            write_lock: Arc::default(),
        }
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    /// Downloaded data such as avatars; safe to delete.
    pub fn cache_directory(&self) -> PathBuf {
        self.directory.join("cache")
    }

    pub fn load_settings(&self) -> Result<Loaded<Settings>, ConfigError> {
        self.load(SETTINGS_FILE)
    }

    pub fn save_settings(&self, settings: &Settings) -> Result<(), ConfigError> {
        self.save(SETTINGS_FILE, &serialize(settings)?)
    }

    pub fn load_profiles(&self) -> Result<Loaded<ProfilesFile>, ConfigError> {
        self.load(PROFILES_FILE)
    }

    pub fn save_profiles(&self, profiles: &ProfilesFile) -> Result<(), ConfigError> {
        self.save(PROFILES_FILE, &serialize(profiles)?)
    }

    pub fn load_state(&self) -> Result<Loaded<AppState>, ConfigError> {
        self.load(STATE_FILE)
    }

    pub fn save_state(&self, state: &AppState) -> Result<(), ConfigError> {
        self.save(STATE_FILE, &serialize(state)?)
    }

    pub fn stage_settings(&self, settings: &Settings) -> Result<(), ConfigError> {
        self.stage(SETTINGS_FILE, serialize(settings)?);
        Ok(())
    }

    pub fn stage_profiles(&self, profiles: &ProfilesFile) -> Result<(), ConfigError> {
        self.stage(PROFILES_FILE, serialize(profiles)?);
        Ok(())
    }

    pub fn stage_state(&self, state: &AppState) -> Result<(), ConfigError> {
        self.stage(STATE_FILE, serialize(state)?);
        Ok(())
    }

    fn stage(&self, name: &'static str, text: String) {
        lock(&self.pending).insert(name, text);
    }

    /// Writes every staged file. Flushes may run concurrently on background
    /// threads; taking the staged text under the write lock guarantees the
    /// newest text is the last one written.
    pub fn flush(&self) -> Result<(), ConfigError> {
        let _write_guard = lock(&self.write_lock);
        let staged = std::mem::take(&mut *lock(&self.pending));
        for (name, text) in staged {
            self.save(name, &text)?;
        }
        Ok(())
    }

    fn load<T: DeserializeOwned + Default>(&self, name: &str) -> Result<Loaded<T>, ConfigError> {
        let path = self.directory.join(name);
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(Loaded {
                    value: T::default(),
                    warning: None,
                });
            }
            Err(error) => return Err(error.into()),
        };
        match toml::from_str(&text) {
            Ok(value) => Ok(Loaded {
                value,
                warning: None,
            }),
            Err(error) => {
                let seconds = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|duration| duration.as_secs())
                    .unwrap_or_default();
                let backup = self.directory.join(format!("{name}.corrupt-{seconds}"));
                fs::rename(&path, &backup)?;
                tracing::warn!("{} is corrupt: {error}", path.display());
                Ok(Loaded {
                    value: T::default(),
                    warning: Some(LoadWarning {
                        file: path,
                        backup,
                        message: error.message().to_string(),
                    }),
                })
            }
        }
    }

    fn save(&self, name: &str, text: &str) -> Result<(), ConfigError> {
        fs::create_dir_all(&self.directory)?;
        let target = self.directory.join(name);
        let temporary = self.directory.join(format!("{name}.tmp"));
        fs::write(&temporary, text)?;
        fs::rename(&temporary, &target)?;
        Ok(())
    }
}

fn serialize<T: Serialize>(value: &T) -> Result<String, ConfigError> {
    Ok(toml::to_string_pretty(value)?)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_profile() -> Profile {
        Profile {
            id: "personal".to_string(),
            name: "Personal".to_string(),
            color: 2,
            author_name: "Ada Lovelace".to_string(),
            author_email: "ada@example.com".to_string(),
            ssh_key_path: Some(PathBuf::from("/home/ada/.ssh/id_ed25519")),
            signing: Some(SigningConfig {
                format: SigningFormat::Ssh,
                key: "/home/ada/.ssh/id_ed25519.pub".to_string(),
                sign_commits: true,
                sign_tags: false,
            }),
            https_accounts: vec![HttpsAccount {
                host: "github.com".to_string(),
                username: "ada".to_string(),
            }],
            clone_directory: Some(PathBuf::from("/home/ada/src")),
            github: Some(GitHubAccount {
                login: "ada".to_string(),
                user_id: 1815,
                name: Some("Ada Lovelace".to_string()),
                avatar_url: "https://avatars.githubusercontent.com/u/1815".to_string(),
                token_source: TokenSource::GithubCli,
            }),
            ai: AiProfileSettings {
                enabled: true,
                chatgpt_registrations: vec!["1cdd380b-8fb1-416d-a687-51e974262ab5".into()],
                active_chatgpt_registration: Some("1cdd380b-8fb1-416d-a687-51e974262ab5".into()),
                chatgpt_model: Some("test-model".into()),
            },
        }
    }

    #[test]
    fn settings_round_trip() {
        let directory = tempfile::tempdir().unwrap();
        let store = ConfigStore::at(directory.path().to_path_buf());
        let settings = Settings {
            appearance: Appearance::System,
            ui_font_size: 15.0,
            diff_layout: DiffLayout::Unified,
            diff_wrap: true,
            pull_mode: PullMode::Rebase,
            auto_fetch_minutes: 5,
            git_executable: Some(PathBuf::from("/usr/bin/git")),
            telemetry: false,
            chatgpt_host_id: Some("urn:uuid:591a10d6-8369-4a68-b081-c54bdf1554ad".into()),
            ..Settings::default()
        };
        store.save_settings(&settings).unwrap();
        let text = fs::read_to_string(directory.path().join(SETTINGS_FILE)).unwrap();
        assert!(text.contains("appearance = \"system\""));
        assert!(text.contains("pull_mode = \"rebase\""));
        assert!(text.contains("telemetry = false"));
        let loaded = store.load_settings().unwrap();
        assert_eq!(loaded.value, settings);
        assert!(loaded.warning.is_none());
    }

    #[test]
    fn profiles_round_trip() {
        let directory = tempfile::tempdir().unwrap();
        let store = ConfigStore::at(directory.path().to_path_buf());
        let profiles = ProfilesFile {
            version: 1,
            profiles: vec![
                sample_profile(),
                Profile {
                    id: "work".to_string(),
                    name: "Work".to_string(),
                    ..Profile::default()
                },
            ],
        };
        store.save_profiles(&profiles).unwrap();
        let text = fs::read_to_string(directory.path().join(PROFILES_FILE)).unwrap();
        assert!(text.contains("format = \"ssh\""));
        assert_eq!(store.load_profiles().unwrap().value, profiles);
    }

    #[test]
    fn old_profiles_and_new_profiles_start_with_ai_off() {
        let profiles: ProfilesFile =
            toml::from_str("version = 1\n[[profiles]]\nid = 'work'\nname = 'Work'\n").unwrap();
        assert_eq!(profiles.profiles[0].ai, AiProfileSettings::default());
        assert_eq!(Profile::default().ai, AiProfileSettings::default());
    }

    #[test]
    fn state_round_trip_and_recents_are_capped() {
        let directory = tempfile::tempdir().unwrap();
        let store = ConfigStore::at(directory.path().to_path_buf());
        let mut state = AppState {
            active_profile_id: Some("personal".to_string()),
            sidebar_width: Some(280.0),
            onboarding_completed: true,
            telemetry_id: Some("5e3f2a1b-8c7d-4e6f-9a0b-1c2d3e4f5a6b".to_string()),
            telemetry_notice_seen: true,
            chatgpt_plan_notice_seen: true,
            window_placement: Some(WindowPlacement {
                x: 40.0,
                y: 60.0,
                width: 1280.0,
                height: 800.0,
                maximized: true,
            }),
            open_tabs: BTreeMap::from([(
                "personal".to_string(),
                OpenTabs {
                    repositories: vec![PathBuf::from("/repo/a"), PathBuf::from("/repo/b")],
                    active: Some(PathBuf::from("/repo/b")),
                },
            )]),
            ..AppState::default()
        };
        for ix in 0..25 {
            state.push_recent("personal", PathBuf::from(format!("/repo/{ix}")), ix);
        }
        state.push_recent("personal", PathBuf::from("/repo/3"), 100);
        state
            .dismissed_identity_banners
            .insert(AppState::banner_key(Path::new("/repo/3"), "personal"));
        let recents = state.recent_for("personal");
        assert_eq!(recents.len(), MAX_RECENT_REPOSITORIES);
        assert_eq!(recents[0].path, PathBuf::from("/repo/3"));
        assert_eq!(recents[1].path, PathBuf::from("/repo/24"));
        assert!(state.recent_for("work").is_empty());
        store.save_state(&state).unwrap();
        assert_eq!(store.load_state().unwrap().value, state);
    }

    #[test]
    fn state_without_onboarding_keys_loads_defaults() {
        let directory = tempfile::tempdir().unwrap();
        let store = ConfigStore::at(directory.path().to_path_buf());
        fs::write(
            directory.path().join(STATE_FILE),
            "version = 1\nactive_profile_id = \"personal\"\n",
        )
        .unwrap();
        let state = store.load_state().unwrap().value;
        assert_eq!(state.active_profile_id.as_deref(), Some("personal"));
        assert!(!state.onboarding_completed);
        assert_eq!(state.window_placement, None);
        assert!(state.open_tabs.is_empty());
    }

    #[test]
    fn profiles_without_sign_tags_sign_tags() {
        let directory = tempfile::tempdir().unwrap();
        let store = ConfigStore::at(directory.path().to_path_buf());
        fs::write(
            directory.path().join(PROFILES_FILE),
            "version = 1\n\n[[profiles]]\nid = \"personal\"\n\n[profiles.signing]\nformat = \"ssh\"\nkey = \"~/.ssh/id_ed25519.pub\"\nsign_commits = true\n",
        )
        .unwrap();
        let profiles = store.load_profiles().unwrap().value;
        let signing = profiles.profiles[0].signing.as_ref().unwrap();
        assert!(signing.sign_tags);
        assert!(signing.has_key());
    }

    #[test]
    fn missing_files_load_defaults() {
        let directory = tempfile::tempdir().unwrap();
        let store = ConfigStore::at(directory.path().join("absent"));
        let settings = store.load_settings().unwrap();
        assert_eq!(settings.value, Settings::default());
        assert!(settings.warning.is_none());
        assert!(store.load_profiles().unwrap().value.profiles.is_empty());
    }

    #[test]
    fn corrupt_file_is_moved_aside_and_defaults_are_used() {
        let directory = tempfile::tempdir().unwrap();
        let store = ConfigStore::at(directory.path().to_path_buf());
        fs::write(directory.path().join(SETTINGS_FILE), "appearance = [oops").unwrap();
        let loaded = store.load_settings().unwrap();
        assert_eq!(loaded.value, Settings::default());
        let warning = loaded.warning.unwrap();
        assert!(!directory.path().join(SETTINGS_FILE).exists());
        assert!(warning.backup.exists());
        assert!(
            warning
                .backup
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("settings.toml.corrupt-")
        );
    }

    #[test]
    fn config_directory_override() {
        let directory = tempfile::tempdir().unwrap();
        // SAFETY: no other test reads or writes RYFT_CONFIG_DIR.
        unsafe { std::env::set_var("RYFT_CONFIG_DIR", directory.path()) };
        let store = ConfigStore::open_default().unwrap();
        unsafe { std::env::remove_var("RYFT_CONFIG_DIR") };
        assert_eq!(store.directory(), directory.path());
    }

    #[test]
    fn active_profile_falls_back_to_first() {
        let profiles = ProfilesFile {
            version: 1,
            profiles: vec![sample_profile()],
        };
        let mut state = AppState {
            active_profile_id: Some("gone".to_string()),
            ..AppState::default()
        };
        assert_eq!(profiles.active(&state).unwrap().id, "personal");
        state.active_profile_id = None;
        assert_eq!(profiles.active(&state).unwrap().id, "personal");
    }

    #[test]
    fn flush_writes_the_newest_staged_text() {
        let directory = tempfile::tempdir().unwrap();
        let store = ConfigStore::at(directory.path().to_path_buf());
        let mut settings = Settings {
            ui_font_size: 14.0,
            ..Settings::default()
        };
        store.stage_settings(&settings).unwrap();
        settings.ui_font_size = 16.0;
        store.clone().stage_settings(&settings).unwrap();
        store.flush().unwrap();
        assert_eq!(store.load_settings().unwrap().value.ui_font_size, 16.0);
        store.flush().unwrap();
        assert_eq!(store.load_settings().unwrap().value, settings);
    }

    #[test]
    fn memory_secret_store() {
        let store = MemorySecretStore::default();
        let key = SecretKey {
            profile_id: "personal".to_string(),
            host: "github.com".to_string(),
            username: "ada".to_string(),
        };
        assert_eq!(store.get(&key).unwrap(), None);
        store.set(&key, "token").unwrap();
        assert_eq!(store.get(&key).unwrap().as_deref(), Some("token"));
        store.delete(&key).unwrap();
        assert_eq!(store.get(&key).unwrap(), None);
        store.delete(&key).unwrap();
    }

    /// Counts reads that reach the wrapped store.
    #[derive(Default)]
    struct CountingStore {
        reads: Arc<std::sync::atomic::AtomicUsize>,
        inner: MemorySecretStore,
    }

    impl SecretStore for CountingStore {
        fn get(&self, key: &SecretKey) -> Result<Option<String>, ConfigError> {
            self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.get(key)
        }

        fn set(&self, key: &SecretKey, secret: &str) -> Result<(), ConfigError> {
            self.inner.set(key, secret)
        }

        fn delete(&self, key: &SecretKey) -> Result<(), ConfigError> {
            self.inner.delete(key)
        }
    }

    #[test]
    fn cached_secret_store_reads_each_secret_once() {
        let counting = CountingStore::default();
        let reads = counting.reads.clone();
        let key = SecretKey {
            profile_id: "personal".to_string(),
            host: "github.com".to_string(),
            username: "ada".to_string(),
        };
        counting.inner.set(&key, "token").unwrap();
        let store = CachedSecretStore::new(counting);
        for _ in 0..3 {
            assert_eq!(store.get(&key).unwrap().as_deref(), Some("token"));
        }
        store.set(&key, "new").unwrap();
        assert_eq!(store.get(&key).unwrap().as_deref(), Some("new"));
        store.delete(&key).unwrap();
        assert_eq!(store.get(&key).unwrap(), None);
        let missing = SecretKey {
            username: "bob".to_string(),
            ..key
        };
        assert_eq!(store.get(&missing).unwrap(), None);
        assert_eq!(store.get(&missing).unwrap(), None);
        assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), 2);
    }
}
