use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    rc::Rc,
    sync::{
        Arc, LazyLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, ResizablePanelEvent, ResizableState, Sizable as _,
    StyledExt as _, TitleBar, WindowExt as _,
    avatar::Avatar,
    button::{Button, ButtonVariants as _},
    command::{Command as PaletteCommand, CommandItem, CommandState},
    dialog::{DialogClose, DialogFooter},
    h_flex, h_resizable,
    kbd::Kbd,
    label::Label,
    list::{List, ListItem, ListState},
    menu::{DropdownMenu as _, PopupMenu},
    notification::Notification,
    popover::Popover,
    progress::Progress as ProgressBar,
    resizable_panel,
    separator::Separator,
    spinner::Spinner,
    status_bar::StatusBar,
    tooltip::Tooltip,
    v_flex,
};
use gpui_kit::{
    AnyElement, AnyWindowHandle, App, AppContext as _, Bounds, ClipboardItem, Context, Div, Entity,
    FocusHandle, Focusable as _, Global, InteractiveElement as _, IntoElement, KeyBinding, Menu,
    MenuItem, MouseButton, ParentElement as _, PathPromptOptions, Pixels, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, SystemMenuType, Task,
    TestSupportExt as _, TitlebarOptions, WeakEntity, Window, WindowBounds, WindowOptions, div,
    point, prelude::FluentBuilder as _, px, size,
};
use ryft_config::{
    AppState, CachedSecretStore, ConfigError, ConfigStore, HttpsAccount, KeyringSecretStore,
    Loaded, OpenTabs, Profile, ProfilesFile, PullMode, SecretKey, SecretStore, Settings,
    WindowPlacement,
};
use ryft_git::{
    CommandErrorKind, CompareMode, GitCli, GitError, HeadState, Oid, Operation, Progress,
    PullStrategy, RepoLocation, ResetMode, RunOptions, SequenceState, SigningTools, SwitchTarget,
};
use ryft_telemetry::event::{
    ActionName, ActionSource, ErrorArea, Hosting, Outcome as TelemetryOutcome, RepositorySource,
    View,
};

use crate::{
    CloneRepository, InitRepository, OpenRepository, OpenSettings, Quit, ResultExt as _,
    ToggleSidebar,
    account::{AccountServices, GateReason},
    brand,
    conflict_view::ConflictView,
    detail_panel::DetailPanel,
    dialogs::{self, BranchChoice, BranchPicker, BranchStart},
    diff_view::DiffView,
    file_view::FileView,
    git_helpers::{AskpassServer, PendingPassphrase, PendingToken, PromptRequest},
    github::{self, GitHubEvent, GitHubRepository, GitHubServices, GitHubSignIn},
    github_view::{self, LogView},
    graph_view::{FocusGraph, GraphView, GraphViewEvent, relative_date},
    keyed_id,
    onboarding::{FinishAction, Onboarding, OnboardingEvent},
    profile, rebase_editor,
    repository::{
        Decision, FileInspection, FileSource, OperationError, RefreshScope, Repository,
        RepositoryEvent, Selection, SuccessAction, short_sha,
    },
    repository_settings,
    repository_switcher::{RepositoryChoice, RepositorySwitcher, repository_name},
    settings_window::{SettingsPage, open_settings, switch_profile},
    sidebar::Sidebar,
    sign_in::{SignIn, SignInEvent},
    signing,
    theme::{self, lane_color},
    ui,
};

const DEFAULT_SIDEBAR_WIDTH: f32 = 260.;
const DEFAULT_DETAIL_WIDTH: f32 = 400.;
const TAB_MIN_WIDTH: f32 = 140.;
/// Narrow enough for a 1080 px wide portrait display.
const MIN_WINDOW_WIDTH: f32 = 800.;
const MIN_WINDOW_HEIGHT: f32 = 680.;
/// Below this window width the network buttons in the title bar drop their
/// labels, so the title bar still fits.
const COMPACT_TITLE_BAR_WIDTH: f32 = 960.;
/// Longer repository and branch names end in "…" in the title bar, so they
/// can't push its other controls off the window.
const TITLE_BAR_NAME_MAX_WIDTH: Pixels = px(100.);
const COMPACT_TITLE_BAR_NAME_MAX_WIDTH: Pixels = px(40.);
/// How many hidden tabs read their repository at the same time.
const HIDDEN_TAB_LOADS: usize = 1;
/// The main window's title bar is taller than the kit's 34 pixels, which
/// left its controls cramped.
pub(crate) const TITLE_BAR_HEIGHT: Pixels = px(42.);
/// Commits below the oldest one being reordered that Reorder also lists, so
/// it can move further down.
const REORDER_OLDER_COMMITS: usize = 10;

static FALLBACK_PROFILE: LazyLock<Profile> = LazyLock::new(|| Profile {
    id: String::new(),
    name: "Default".to_string(),
    ..Profile::default()
});

pub struct AppServices {
    pub config: ConfigStore,
    pub settings: Settings,
    pub profiles: ProfilesFile,
    pub state: AppState,
    pub secrets: Arc<dyn SecretStore>,
    #[cfg(feature = "chatgpt-plan-preview")]
    pub(crate) ai_requests: crate::ai_requests::Requests,
    #[cfg(feature = "chatgpt-plan-preview")]
    pub(crate) chatgpt_client: ryft_ai::Client,
    #[cfg(feature = "chatgpt-plan-preview")]
    pub ai_chatgpt_secrets: Arc<dyn SecretStore>,
    #[cfg(feature = "chatgpt-plan-preview")]
    pub(crate) chatgpt_work: crate::chatgpt_settings::Work,
    /// Where Send Report posts reviewed AI error reports.
    #[cfg(feature = "chatgpt-plan-preview")]
    pub(crate) ai_report_url: String,
    pub git: Option<GitCli>,
    pub git_error: Option<String>,
    /// The Git LFS version, when `git lfs` is installed.
    pub git_lfs: Option<String>,
    /// The signing programs, detected with git.
    pub signing_tools: SigningTools,
    pub main_window: Option<AnyWindowHandle>,
    pub workspace: Option<WeakEntity<Workspace>>,
    pub askpass: Option<AskpassServer>,
    /// The executable git runs for prompts and rebase editing: Ryft itself in
    /// helper mode (tests point it at the built `ryft` binary).
    pub helper_program: Option<PathBuf>,
    pub github: GitHubServices,
    pub account: AccountServices,
}

impl Global for AppServices {}

impl AppServices {
    pub fn global(cx: &App) -> &AppServices {
        cx.global::<AppServices>()
    }

    pub fn active_profile(&self) -> &Profile {
        self.profiles
            .active(&self.state)
            .unwrap_or(&FALLBACK_PROFILE)
    }

    /// Records the changed settings for telemetry, which also turns
    /// telemetry on or off with its setting.
    pub fn update_settings(cx: &mut App, update: impl FnOnce(&mut Settings)) {
        let services = cx.global_mut::<AppServices>();
        let previous = services.settings.clone();
        update(&mut services.settings);
        let staged = services.config.stage_settings(&services.settings);
        let current = services.settings.clone();
        Self::flush(staged, cx);
        if previous != current {
            crate::telemetry::settings_changed(&previous, &current, cx);
        }
    }

    pub fn update_profiles(cx: &mut App, update: impl FnOnce(&mut ProfilesFile, &mut AppState)) {
        let services = cx.global_mut::<AppServices>();
        update(&mut services.profiles, &mut services.state);
        let staged = services
            .config
            .stage_profiles(&services.profiles)
            .and_then(|()| services.config.stage_state(&services.state));
        Self::flush(staged, cx);
    }

    pub fn update_state(cx: &mut App, update: impl FnOnce(&mut AppState)) {
        let services = cx.global_mut::<AppServices>();
        update(&mut services.state);
        let staged = services.config.stage_state(&services.state);
        Self::flush(staged, cx);
    }

    fn flush(staged: Result<(), ConfigError>, cx: &mut App) {
        if staged.log_err().is_none() {
            return;
        }
        let config = cx.global::<AppServices>().config.clone();
        cx.background_spawn(async move {
            config.flush().log_err();
        })
        .detach();
    }

    pub fn load(config: ConfigStore, secrets: Arc<dyn SecretStore>) -> (AppServices, Vec<String>) {
        let mut warnings = Vec::new();
        let settings = take_loaded(config.load_settings(), &mut warnings);
        let profiles = take_loaded(config.load_profiles(), &mut warnings);
        let state = take_loaded(config.load_state(), &mut warnings);
        let github = GitHubServices::new(config.cache_directory());
        let services = AppServices {
            config,
            settings,
            profiles,
            state,
            #[cfg(feature = "chatgpt-plan-preview")]
            ai_chatgpt_secrets: secrets.clone(),
            #[cfg(feature = "chatgpt-plan-preview")]
            chatgpt_work: crate::chatgpt_settings::Work::default(),
            #[cfg(feature = "chatgpt-plan-preview")]
            ai_requests: crate::ai_requests::Requests::default(),
            #[cfg(feature = "chatgpt-plan-preview")]
            chatgpt_client: ryft_ai::Client::default(),
            #[cfg(feature = "chatgpt-plan-preview")]
            ai_report_url: crate::ai_report::endpoint(),
            secrets,
            git: None,
            git_error: None,
            git_lfs: None,
            signing_tools: SigningTools::default(),
            main_window: None,
            workspace: None,
            askpass: None,
            helper_program: std::env::current_exe().log_err(),
            github,
            account: AccountServices::new(),
        };
        (services, warnings)
    }
}

/// Starts the askpass server and routes interactive prompts to the main
/// window.
pub fn start_askpass(cx: &mut App) {
    let Some(program) = AppServices::global(cx).helper_program.clone() else {
        tracing::warn!("credential prompts are unavailable: Ryft's executable path is unknown");
        return;
    };
    let Some((server, prompts)) = AskpassServer::start(program).log_err() else {
        return;
    };
    cx.global_mut::<AppServices>().askpass = Some(server);
    cx.spawn(async move |cx| {
        while let Ok(request) = prompts.recv().await {
            cx.update(|cx| show_prompt(request, cx));
        }
    })
    .detach();
}

/// Opens the prompt in the active window (Test Signing runs from Settings),
/// else the main window. Dropping the request without a window answers the
/// prompt with "no answer".
fn show_prompt(request: PromptRequest, cx: &mut App) {
    let active = cx.active_window();
    let Some(window) = active.or(AppServices::global(cx).main_window) else {
        return;
    };
    window
        .update(cx, |_, window, cx| {
            // A command can run while Ryft is hidden or behind other apps.
            if active.is_none() {
                window.activate_window();
                window.request_attention();
            }
            dialogs::open_prompt(request, window, cx)
        })
        .log_err();
}

/// Remembers passphrases the user asked to keep in the keychain.
pub fn save_pending_passphrases(passphrases: Vec<PendingPassphrase>, cx: &mut App) {
    let secrets = AppServices::global(cx).secrets.clone();
    cx.background_spawn(async move {
        for pending in passphrases {
            secrets
                .set(
                    &signing::passphrase_key(&pending.profile_id, &pending.key_path),
                    &pending.passphrase,
                )
                .log_err();
        }
    })
    .detach();
}

/// Stores tokens entered during a successful operation and records the HTTPS
/// account on its profile.
pub fn save_pending_tokens(tokens: Vec<PendingToken>, cx: &mut App) {
    AppServices::update_profiles(cx, |profiles, _| {
        for token in &tokens {
            if let Some(profile) = profiles
                .profiles
                .iter_mut()
                .find(|profile| profile.id == token.profile_id)
                && !profile
                    .https_accounts
                    .iter()
                    .any(|account| account.host == token.host && account.username == token.username)
            {
                profile.https_accounts.push(HttpsAccount {
                    host: token.host.clone(),
                    username: token.username.clone(),
                });
            }
        }
    });
    let secrets = AppServices::global(cx).secrets.clone();
    cx.background_spawn(async move {
        for token in tokens {
            let key = SecretKey {
                profile_id: token.profile_id,
                host: token.host,
                username: token.username,
            };
            github::store_https_token(&*secrets, &key, &token.token).log_err();
        }
    })
    .detach();
}

fn take_loaded<T: Default>(
    result: Result<Loaded<T>, ConfigError>,
    warnings: &mut Vec<String>,
) -> T {
    match result {
        Ok(loaded) => {
            if let Some(warning) = loaded.warning {
                warnings.push(warning.to_string());
            }
            loaded.value
        }
        Err(error) => {
            warnings.push(error.to_string());
            T::default()
        }
    }
}

/// `background` starts Ryft for the `ryft` command without taking focus:
/// its window stays hidden on macOS and minimized elsewhere until a request
/// needs the user, and Ryft quits again when it's never used.
pub fn run_app(path: Option<PathBuf>, background: bool) {
    let app = gpui_kit::application().with_assets(gpui_kit::assets::AllAssets);
    // Clicking the Dock icon shows a window the command started hidden.
    app.on_reopen(|cx| {
        if let Some(window) = cx
            .try_global::<AppServices>()
            .and_then(|services| services.main_window)
        {
            window
                .update(cx, |_, window, _| window.activate_window())
                .log_err();
        }
    });
    app.run(move |cx| {
        gpui_kit::init(cx);
        let mut startup_warnings = Vec::new();
        let config = ConfigStore::open_default().unwrap_or_else(|error| {
            startup_warnings.push(format!(
                "{error}. Settings won't be saved between sessions."
            ));
            ConfigStore::at(std::env::temp_dir().join("ryft-config"))
        });
        let secrets = Arc::new(CachedSecretStore::new(KeyringSecretStore));
        let (services, warnings) = AppServices::load(config, secrets);
        #[cfg(feature = "chatgpt-plan-preview")]
        let services = AppServices {
            #[cfg(windows)]
            ai_chatgpt_secrets: Arc::new(ryft_config::WindowsProtectedSecretStore::new(
                services.config.directory().join("chatgpt-sessions"),
            )),
            #[cfg(not(windows))]
            ai_chatgpt_secrets: Arc::new(KeyringSecretStore),
            ..services
        };
        startup_warnings.extend(warnings);
        init(services, cx);
        start_askpass(cx);
        crate::cli_requests::start(cx);
        detect_git(cx);
        crate::updater::init(cx);
        crate::telemetry::init(cx);
        crate::account::init(cx);
        crate::github::preload_repositories(cx);
        open_main_window(path, startup_warnings, background, cx).log_err();
        crate::telemetry::app_started(cx);
        crate::telemetry::show_notice(cx);
        crate::whats_new::show_after_update(cx);
        if background {
            crate::cli_requests::quit_when_unused(cx);
        } else {
            cx.activate(true);
        }
    });
}

/// Installs app-wide state, themes and bindings. Call after `gpui_kit::init`.
pub fn init(services: AppServices, cx: &mut App) {
    theme::init(cx);
    cx.set_global(services);
    ensure_default_profile(cx);
    let settings = AppServices::global(cx).settings.clone();
    theme::apply(&settings, None, cx);
    init_actions(cx);
    crate::github::init(cx);
}

fn ensure_default_profile(cx: &mut App) {
    if !AppServices::global(cx).profiles.profiles.is_empty() {
        return;
    }
    let identity = ryft_git::global_identity();
    AppServices::update_profiles(cx, |profiles, state| {
        let profile = Profile {
            name: "Default".to_string(),
            color: 0,
            author_name: identity
                .as_ref()
                .map(|identity| identity.name.clone())
                .unwrap_or_default(),
            author_email: identity.map(|identity| identity.email).unwrap_or_default(),
            ..Profile::default()
        };
        state.active_profile_id = Some(profile.id.clone());
        profiles.profiles.push(profile);
    });
}

/// GUI apps launched from Finder inherit a minimal PATH, so read the PATH a
/// login shell would see before looking for git.
fn detect_git(cx: &mut App) {
    let explicit = AppServices::global(cx).settings.git_executable.clone();
    let (sender, receiver) = smol::channel::bounded(1);
    std::thread::spawn(move || {
        let path_env = if cfg!(any(target_os = "macos", target_os = "linux")) {
            login_shell_path()
        } else {
            None
        };
        let result = GitCli::detect(explicit.as_deref(), path_env)
            .map(|git| {
                let lfs = git.lfs_version();
                let signing_tools = SigningTools::detect(&git);
                (git, lfs, signing_tools)
            })
            .map_err(|error| error.to_string());
        if sender.send_blocking(result).is_err() {
            tracing::debug!("git detection finished after shutdown");
        }
    });
    cx.spawn(async move |cx| {
        let Ok(result) = receiver.recv().await else {
            return;
        };
        cx.update(|cx| {
            let services = cx.global_mut::<AppServices>();
            match result {
                Ok((git, lfs, signing_tools)) => {
                    tracing::info!("using git at {}", git.program().display());
                    let version = git.version().to_string();
                    services.git = Some(git);
                    services.git_error = None;
                    services.git_lfs = lfs;
                    services.signing_tools = signing_tools;
                    crate::telemetry::git_detected(Some(&version), cx);
                }
                Err(error) => {
                    tracing::error!("{error}");
                    services.git = None;
                    services.git_error = Some(error);
                    services.git_lfs = None;
                    crate::telemetry::git_detected(None, cx);
                }
            }
            cx.refresh_windows();
        });
    })
    .detach();
}

pub fn redetect_git(cx: &mut App) {
    detect_git(cx);
}

/// Asks for a git executable, saves it and detects git again.
pub fn choose_git_executable(cx: &mut App) {
    let paths = cx.prompt_for_paths(PathPromptOptions {
        files: true,
        directories: false,
        multiple: false,
        prompt: Some("Use".into()),
    });
    cx.spawn(async move |cx| {
        let Ok(Ok(Some(paths))) = paths.await else {
            return;
        };
        let Some(path) = paths.into_iter().next() else {
            return;
        };
        cx.update(|cx| {
            AppServices::update_settings(cx, |settings| settings.git_executable = Some(path));
            redetect_git(cx);
        });
    })
    .detach();
}

pub(crate) fn login_shell_path() -> Option<OsString> {
    const MARKER: &str = "__RYFT_PATH__";
    let shell = std::env::var_os("SHELL")?;
    let mut child = Command::new(shell)
        .args(["-l", "-c", "printf \"__RYFT_PATH__%s\" \"$PATH\""])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .log_err()?;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            _ => {
                tracing::warn!("login shell didn't report PATH within 5 s");
                child.kill().log_err();
                child.wait().log_err();
                return None;
            }
        }
    }
    let output = child.wait_with_output().log_err()?;
    let text = String::from_utf8_lossy(&output.stdout);
    let path = text.split_once(MARKER)?.1.trim();
    (!path.is_empty()).then(|| OsString::from(path))
}

fn init_actions(cx: &mut App) {
    let is_mac = cx.platform_info().is_mac();
    macro_rules! key {
        ($keys:literal) => {
            if is_mac {
                concat!("cmd-", $keys)
            } else {
                concat!("ctrl-", $keys)
            }
        };
    }
    let context = Some("Workspace");
    cx.bind_keys([
        KeyBinding::new(key!("o"), OpenRepository, context),
        KeyBinding::new(key!("shift-o"), CloneRepository, context),
        KeyBinding::new(key!("alt-n"), InitRepository, context),
        KeyBinding::new(key!("k"), crate::CommandPalette, context),
        KeyBinding::new(key!("f"), crate::FocusSearch, context),
        KeyBinding::new(key!("r"), crate::Refresh, context),
        KeyBinding::new(key!("shift-f"), crate::Fetch, context),
        KeyBinding::new(key!("shift-l"), crate::Pull, context),
        KeyBinding::new(key!("shift-u"), crate::Push, context),
        KeyBinding::new(key!("b"), crate::NewBranch, context),
        KeyBinding::new(key!("shift-s"), crate::StashChanges, context),
        KeyBinding::new(key!("shift-a"), crate::StageAll, context),
        KeyBinding::new(key!("alt-p"), crate::SwitchProfile, context),
        KeyBinding::new(key!("p"), crate::SwitchRepository, context),
        KeyBinding::new(key!("\\"), ToggleSidebar, context),
        KeyBinding::new(key!("z"), crate::UndoOperation, context),
        KeyBinding::new(key!("shift-z"), crate::RedoOperation, context),
        KeyBinding::new(key!("t"), crate::NewTab, context),
        KeyBinding::new(key!("w"), crate::CloseTab, context),
        KeyBinding::new("ctrl-tab", crate::NextTab, context),
        KeyBinding::new("ctrl-shift-tab", crate::PreviousTab, context),
        KeyBinding::new(key!(","), OpenSettings, None),
        KeyBinding::new(key!("q"), Quit, None),
        KeyBinding::new(key!("/"), crate::ShowShortcuts, None),
    ]);
    if !is_mac {
        cx.bind_keys([KeyBinding::new("ctrl-y", crate::RedoOperation, context)]);
    }
    if is_mac {
        cx.bind_keys([
            KeyBinding::new("cmd-h", crate::HideRyft, None),
            KeyBinding::new("alt-cmd-h", crate::HideOthers, None),
            KeyBinding::new("cmd-m", crate::Minimize, None),
            KeyBinding::new("ctrl-cmd-f", crate::ToggleFullScreen, None),
            KeyBinding::new("cmd-shift-]", crate::NextTab, context),
            KeyBinding::new("cmd-shift-[", crate::PreviousTab, context),
        ]);
    }
    cx.on_action(|_: &Quit, cx| cx.quit());
    cx.on_action(|_: &OpenSettings, cx| {
        if !crate::account::is_locked(cx) {
            open_settings(SettingsPage::General, cx)
        }
    });
    cx.on_action(|_: &crate::ManageProfiles, cx| {
        if !crate::account::is_locked(cx) {
            crate::telemetry::view_opened(View::ProfileManager, cx);
            open_settings(SettingsPage::Profiles, cx)
        }
    });
    cx.on_action(|_: &crate::ShowShortcuts, cx| {
        if !crate::account::is_locked(cx) {
            crate::telemetry::view_opened(View::Shortcuts, cx);
            open_settings(SettingsPage::Shortcuts, cx)
        }
    });
    cx.on_action(|_: &crate::About, cx| crate::about::open_about(cx));
    cx.on_action(|_: &crate::WhatsNew, cx| crate::whats_new::open_whats_new(cx));
    cx.on_action(|_: &crate::CheckForUpdates, cx| crate::updater::check_now(cx));
    cx.on_action(|_: &crate::RestartToUpdate, cx| crate::updater::restart_to_update(cx));
    cx.on_action(|_: &crate::ShowOnboarding, cx| {
        if !crate::account::is_locked(cx) {
            show_onboarding(cx)
        }
    });
    cx.on_action(|_: &crate::SignOutOfRyft, cx| crate::account::sign_out(cx));
    cx.on_action(|action: &crate::SwitchToProfile, cx| switch_profile(&action.id, cx));
    cx.on_action(|action: &crate::OpenUrl, cx| cx.open_url(&action.url));
    cx.on_action(|_: &crate::HideRyft, cx| cx.hide());
    cx.on_action(|_: &crate::HideOthers, cx| cx.hide_other_apps());
    cx.on_action(|_: &crate::ShowAll, cx| cx.unhide_other_apps());
    cx.on_action(|_: &crate::Minimize, cx| {
        update_active_window(cx, |window| window.minimize_window())
    });
    cx.on_action(|_: &crate::Zoom, cx| update_active_window(cx, |window| window.zoom_window()));
    cx.on_action(|_: &crate::ToggleFullScreen, cx| {
        update_active_window(cx, |window| window.toggle_fullscreen())
    });
    crate::graph_view::init(cx);
    crate::detail_panel::init(cx);
    crate::diff_view::init(cx);
    crate::file_view::init(cx);
    crate::onboarding::init(cx);
    use gpui_kit::component::input;
    cx.set_menus(vec![
        Menu::new("Ryft").items([
            MenuItem::action("About Ryft", crate::About),
            MenuItem::action("What's New in Ryft", crate::WhatsNew),
            MenuItem::action("Check for Updates…", crate::CheckForUpdates),
            MenuItem::separator(),
            MenuItem::action("Settings…", OpenSettings),
            MenuItem::action("Set Up Ryft…", crate::ShowOnboarding),
            MenuItem::action("Sign Out of Ryft", crate::SignOutOfRyft),
            MenuItem::separator(),
            MenuItem::os_submenu("Services", SystemMenuType::Services),
            MenuItem::separator(),
            MenuItem::action("Hide Ryft", crate::HideRyft),
            MenuItem::action("Hide Others", crate::HideOthers),
            MenuItem::action("Show All", crate::ShowAll),
            MenuItem::separator(),
            MenuItem::action("Quit Ryft", Quit),
        ]),
        Menu::new("File").items([
            MenuItem::action("Open Repository…", OpenRepository),
            MenuItem::action("Clone Repository…", CloneRepository),
            MenuItem::action("New Repository…", InitRepository),
            MenuItem::action("New Tab", crate::NewTab),
            MenuItem::action("Close Tab", crate::CloseTab),
            MenuItem::separator(),
            MenuItem::action("Switch Repository…", crate::SwitchRepository),
        ]),
        Menu::new("Edit").items([
            MenuItem::action("Undo", input::Undo),
            MenuItem::action("Redo", input::Redo),
            MenuItem::separator(),
            MenuItem::action("Cut", input::Cut),
            MenuItem::action("Copy", input::Copy),
            MenuItem::action("Paste", input::Paste),
            MenuItem::action("Select All", input::SelectAll),
        ]),
        Menu::new("View").items([
            MenuItem::action("Command Palette…", crate::CommandPalette),
            MenuItem::action("Search Commits", crate::FocusSearch),
            MenuItem::separator(),
            MenuItem::action("Toggle Sidebar", ToggleSidebar),
            MenuItem::separator(),
            MenuItem::action("Enter Full Screen", crate::ToggleFullScreen),
        ]),
        Menu::new("Repository").items([
            MenuItem::action("Undo", crate::UndoOperation),
            MenuItem::action("Redo", crate::RedoOperation),
            MenuItem::separator(),
            MenuItem::action("Fetch", crate::Fetch),
            MenuItem::action("Pull", crate::Pull),
            MenuItem::action("Push", crate::Push),
            MenuItem::separator(),
            MenuItem::action("New Branch…", crate::NewBranch),
            MenuItem::action("Stash Changes", crate::StashChanges),
            MenuItem::action("Pop Stash", crate::PopStash),
            MenuItem::action(
                "New Worktree…",
                crate::NewWorktree {
                    branch: SharedString::default(),
                },
            ),
            MenuItem::separator(),
            MenuItem::action("Update Submodules", crate::UpdateSubmodules),
            MenuItem::action("Pull LFS Files", crate::PullLfsFiles),
            MenuItem::separator(),
            MenuItem::action("Refresh", crate::Refresh),
            MenuItem::action("Repository Settings…", crate::RepositorySettings),
            MenuItem::action("Open in Terminal", crate::OpenInTerminal),
            MenuItem::separator(),
            MenuItem::action(
                "Create Pull Request…",
                crate::CreatePullRequest {
                    branch: SharedString::default(),
                },
            ),
            MenuItem::action(
                "Create Tag…",
                crate::CreateTagAt {
                    oid: SharedString::default(),
                },
            ),
            MenuItem::action("Undo Last Commit", crate::UndoLastCommit),
            MenuItem::action("Recover from Reflog…", crate::ShowReflog),
            MenuItem::action("Convert Hash Algorithm…", crate::ConvertRepository),
            MenuItem::separator(),
            MenuItem::action("Switch Profile…", crate::SwitchProfile),
        ]),
        Menu::new("Window").items([
            MenuItem::action("Minimize", crate::Minimize),
            MenuItem::action("Zoom", crate::Zoom),
            MenuItem::separator(),
            MenuItem::action("Next Tab", crate::NextTab),
            MenuItem::action("Previous Tab", crate::PreviousTab),
        ]),
        Menu::new("Help").items([
            MenuItem::action("Keyboard Shortcuts", crate::ShowShortcuts),
            MenuItem::action(
                "Git Documentation",
                crate::OpenUrl {
                    url: "https://git-scm.com/doc".into(),
                },
            ),
        ]),
    ]);
}

/// Brings the main window forward on the setup assistant.
pub fn show_onboarding(cx: &mut App) {
    let services = AppServices::global(cx);
    let workspace = services.workspace.as_ref().and_then(WeakEntity::upgrade);
    let (Some(workspace), Some(handle)) = (workspace, services.main_window) else {
        return;
    };
    handle
        .update(cx, |_, window, cx| {
            window.activate_window();
            workspace.update(cx, |workspace, cx| workspace.show_onboarding(window, cx))
        })
        .log_err();
}

/// Locks the main window behind the Ryft sign-in screen.
pub fn show_sign_in(reason: GateReason, cx: &mut App) {
    let services = AppServices::global(cx);
    let workspace = services.workspace.as_ref().and_then(WeakEntity::upgrade);
    let (Some(workspace), Some(handle)) = (workspace, services.main_window) else {
        return;
    };
    handle
        .update(cx, |_, window, cx| {
            workspace.update(cx, |workspace, cx| {
                workspace.show_sign_in(reason, window, cx)
            })
        })
        .log_err();
}

fn update_active_window(cx: &mut App, update: impl FnOnce(&Window)) {
    if let Some(window) = cx.active_window() {
        window.update(cx, |_, window, _| update(window)).log_err();
    }
}

/// The saved frame when it is still usable: large enough for the minimum
/// size and at least partly on a connected display.
fn restored_bounds(
    placement: &WindowPlacement,
    displays: &[Bounds<Pixels>],
) -> Option<WindowBounds> {
    if placement.width < MIN_WINDOW_WIDTH || placement.height < MIN_WINDOW_HEIGHT {
        return None;
    }
    let bounds = Bounds {
        origin: point(px(placement.x), px(placement.y)),
        size: size(px(placement.width), px(placement.height)),
    };
    if !displays.iter().any(|display| display.intersects(&bounds)) {
        return None;
    }
    Some(if placement.maximized {
        WindowBounds::Maximized(bounds)
    } else {
        WindowBounds::Windowed(bounds)
    })
}

fn open_main_window(
    path: Option<PathBuf>,
    warnings: Vec<String>,
    background: bool,
    cx: &mut App,
) -> anyhow::Result<()> {
    let displays: Vec<Bounds<Pixels>> = cx
        .displays()
        .iter()
        .map(|display| display.bounds())
        .collect();
    let window_bounds = AppServices::global(cx)
        .state
        .window_placement
        .as_ref()
        .and_then(|placement| restored_bounds(placement, &displays))
        .unwrap_or_else(|| WindowBounds::centered(size(px(1440.), px(900.)), cx));
    let options = WindowOptions {
        window_bounds: Some(window_bounds),
        window_min_size: Some(size(px(MIN_WINDOW_WIDTH), px(MIN_WINDOW_HEIGHT))),
        app_id: Some("dev.ryft.Ryft".into()),
        // The traffic lights stay centered in the taller title bar.
        titlebar: Some(TitlebarOptions {
            traffic_light_position: Some(point(px(13.), px(13.))),
            ..TitleBar::title_bar_options()
        }),
        focus: !background,
        // Only macOS shows a hidden window when it's activated later.
        show: !(background && cfg!(target_os = "macos")),
        ..TitleBar::window_options()
    };
    let (handle, _) = gpui_kit::open_window(options, cx, |window, cx| {
        cx.new(|cx| Workspace::new(path, warnings, window, cx))
    })?;
    if background && !cfg!(target_os = "macos") {
        handle
            .update(cx, |_, window, _| window.minimize_window())
            .log_err();
    }
    cx.global_mut::<AppServices>().main_window = Some(handle);
    Ok(())
}

/// How many commits of `range` that aren't among `targets` sit between the
/// oldest and newest of them; squashing moves them after the squashed commit.
fn squash_moved_commits(range: &ryft_git::EditRange, targets: &[Oid]) -> usize {
    let positions: Vec<usize> = range
        .commits
        .iter()
        .enumerate()
        .filter(|(_, commit)| targets.contains(&commit.oid))
        .map(|(ix, _)| ix)
        .collect();
    match (positions.first(), positions.last()) {
        (Some(first), Some(last)) => last - first + 1 - positions.len(),
        _ => 0,
    }
}

/// The tabs `profile_id` had open that still exist, and which of them was
/// shown.
fn saved_tabs(state: &AppState, profile_id: &str) -> (Vec<PathBuf>, Option<usize>) {
    let Some(tabs) = state.open_tabs.get(profile_id) else {
        return (Vec::new(), None);
    };
    let paths: Vec<PathBuf> = tabs
        .repositories
        .iter()
        .filter(|path| path.exists())
        .cloned()
        .collect();
    let active = tabs
        .active
        .as_ref()
        .and_then(|active| paths.iter().position(|path| path == active));
    (paths, active)
}

/// Repositories to open with how each was reached, and which one to show.
type StartupTabs = (Vec<(PathBuf, RepositorySource)>, Option<usize>);

/// The tabs to open at launch: the ones the active profile had open last
/// time, plus the repository given on the command line, which is shown.
/// Without either, the profile's most recent repository.
fn startup_tabs(path: Option<PathBuf>, cx: &App) -> StartupTabs {
    let services = AppServices::global(cx);
    let state = &services.state;
    let (paths, mut active) = saved_tabs(state, &services.active_profile().id);
    let mut tabs: Vec<(PathBuf, RepositorySource)> = paths
        .into_iter()
        .map(|path| (path, RepositorySource::Restored))
        .collect();
    if let Some(path) = path {
        active = Some(match tabs.iter().position(|(open, _)| *open == path) {
            Some(ix) => ix,
            None => {
                tabs.push((path, RepositorySource::CommandLine));
                tabs.len() - 1
            }
        });
    }
    if tabs.is_empty()
        && let Some(recent) = state
            .recent_for(&services.active_profile().id)
            .first()
            .map(|recent| recent.path.clone())
            .filter(|path| path.exists())
    {
        tabs.push((recent, RepositorySource::Recent));
        active = Some(0);
    }
    (tabs, active)
}

struct OpenProject {
    repository: Entity<Repository>,
    sidebar: Entity<Sidebar>,
    graph: Entity<GraphView>,
    detail: Entity<DetailPanel>,
    diff: Entity<DiffView>,
    conflict: Entity<ConflictView>,
    branch_picker: Entity<ListState<BranchPicker>>,
    github: Entity<GitHubRepository>,
    log_view: Entity<LogView>,
    file_view: Entity<FileView>,
    _subscriptions: Vec<Subscription>,
}

pub struct Workspace {
    focus_handle: FocusHandle,
    split: Entity<ResizableState>,
    /// The open repositories, one per tab.
    projects: Vec<OpenProject>,
    /// The shown tab; `None` shows the welcome screen with the tabs kept open.
    active: Option<usize>,
    sidebar_visible: bool,
    cloning: Option<CloneState>,
    _clone_task: Task<()>,
    show_remote_branches: bool,
    /// The profile whose tabs are open.
    profile_id: String,
    /// Bumped when the profile's tabs replace the open ones, so repositories
    /// still being opened for the previous profile don't join them.
    tabs_generation: u64,
    repository_switcher: Entity<ListState<RepositorySwitcher>>,
    onboarding: Option<Entity<Onboarding>>,
    onboarding_subscription: Option<Subscription>,
    sign_in: Option<Entity<SignIn>>,
    sign_in_subscription: Option<Subscription>,
    /// The repositories to open, and which of them to show, once the sign-in
    /// screen or first-run assistant closes.
    pending_startup: Option<StartupTabs>,
    placement_task: Task<()>,
    _subscriptions: Vec<Subscription>,
}

struct CloneState {
    label: SharedString,
    progress: Option<Progress>,
    cancel: Arc<AtomicBool>,
}

impl Workspace {
    pub fn new(
        path: Option<PathBuf>,
        warnings: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.global_mut::<AppServices>().workspace = Some(cx.entity().downgrade());
        let focus_handle = cx.focus_handle().tab_stop(true);
        focus_handle.focus(window, cx);
        let split = cx.new(|_| ResizableState::default());
        let subscriptions = vec![
            cx.on_release(|_, cx| cx.quit()),
            cx.subscribe(&split, |_, split, event: &ResizablePanelEvent, cx| {
                let ResizablePanelEvent::Resized = event;
                let sizes = split.read(cx).sizes().clone();
                if sizes.len() == 3 {
                    AppServices::update_state(cx, |state| {
                        state.sidebar_width = Some(f32::from(sizes[0]));
                        state.detail_width = Some(f32::from(sizes[2]));
                    });
                }
            }),
            cx.observe_global::<AppServices>(|this: &mut Self, cx| {
                let show_remote_branches = AppServices::global(cx).settings.show_remote_branches;
                if show_remote_branches != this.show_remote_branches {
                    this.show_remote_branches = show_remote_branches;
                    for project in &this.projects {
                        project
                            .repository
                            .update(cx, |repository, cx| repository.reload_history(cx));
                    }
                }
                cx.notify()
            }),
            // Each profile has its own tabs.
            cx.observe_global_in::<AppServices>(window, |this: &mut Self, window, cx| {
                let profile_id = AppServices::global(cx).active_profile().id.clone();
                if profile_id != this.profile_id {
                    this.profile_id = profile_id;
                    this.show_profile_tabs(window, cx);
                }
            }),
            cx.observe_window_appearance(window, |_, window, cx| {
                let settings = AppServices::global(cx).settings.clone();
                if settings.appearance == ryft_config::Appearance::System {
                    theme::apply(&settings, Some(window), cx);
                }
            }),
            cx.observe_window_bounds(window, |this, window, cx| this.save_placement(window, cx)),
            cx.observe_window_activation(window, |this, window, cx| {
                crate::telemetry::window_activated(window.is_window_active(), cx);
                if window.is_window_active()
                    && let Some(repository) = this.repository()
                {
                    repository.update(cx, |repository, cx| {
                        repository.refresh(RefreshScope::ALL, cx)
                    });
                }
            }),
        ];
        let settings = AppServices::global(cx).settings.clone();
        theme::apply(&settings, Some(window), cx);
        for warning in warnings {
            crate::telemetry::error_shown(ErrorArea::Config, None, cx);
            window.push_notification(
                Notification::warning(warning)
                    .title("Configuration problem")
                    .autohide(false),
                cx,
            );
        }
        let weak_workspace = cx.entity().downgrade();
        let repository_switcher = cx.new(|cx| {
            ListState::new(RepositorySwitcher::new(weak_workspace), window, cx).searchable(true)
        });
        let mut workspace = Self {
            focus_handle,
            split,
            projects: Vec::new(),
            active: None,
            sidebar_visible: true,
            cloning: None,
            _clone_task: Task::ready(()),
            show_remote_branches: AppServices::global(cx).settings.show_remote_branches,
            profile_id: AppServices::global(cx).active_profile().id.clone(),
            tabs_generation: 0,
            repository_switcher,
            onboarding: None,
            onboarding_subscription: None,
            sign_in: None,
            sign_in_subscription: None,
            pending_startup: None,
            placement_task: Task::ready(()),
            _subscriptions: subscriptions,
        };
        let (paths, active) = startup_tabs(path, cx);
        if let Some(reason) = crate::account::gate_reason(cx) {
            workspace.pending_startup = Some((paths, active));
            workspace.show_sign_in(reason, window, cx);
        } else if !AppServices::global(cx).state.onboarding_completed {
            workspace.pending_startup = Some((paths, active));
            workspace.show_onboarding(window, cx);
        } else if !paths.is_empty() {
            workspace.open_paths(paths, active, window, cx);
        }
        workspace
    }

    /// Shows the Ryft sign-in screen in place of the workspace until the
    /// account is confirmed.
    pub fn show_sign_in(
        &mut self,
        reason: GateReason,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(sign_in) = &self.sign_in {
            sign_in.update(cx, |sign_in, cx| sign_in.set_reason(reason, cx));
            return;
        }
        let sign_in = cx.new(|cx| SignIn::new(reason, cx));
        sign_in.focus_handle(cx).focus(window, cx);
        self.sign_in_subscription = Some(cx.subscribe_in(
            &sign_in,
            window,
            |this, _, event: &SignInEvent, window, cx| {
                let SignInEvent::Unlocked = event;
                this.sign_in = None;
                this.sign_in_subscription = None;
                this.focus_handle.focus(window, cx);
                if !AppServices::global(cx).state.onboarding_completed {
                    this.show_onboarding(window, cx);
                } else if let Some((paths, active)) = this.pending_startup.take() {
                    this.open_paths(paths, active, window, cx);
                }
                cx.notify();
            },
        ));
        self.sign_in = Some(sign_in);
        cx.notify();
    }

    /// Shows the setup assistant in place of the workspace until it finishes.
    pub fn show_onboarding(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.onboarding.is_some() || self.sign_in.is_some() {
            return;
        }
        let onboarding = cx.new(|cx| Onboarding::new(window, cx));
        onboarding.focus_handle(cx).focus(window, cx);
        self.onboarding_subscription = Some(cx.subscribe_in(
            &onboarding,
            window,
            |this, _, event: &OnboardingEvent, window, cx| {
                let OnboardingEvent::Finished(action) = event;
                this.onboarding = None;
                this.onboarding_subscription = None;
                this.focus_handle.focus(window, cx);
                match action.clone() {
                    FinishAction::None => {
                        if let Some((paths, active)) = this.pending_startup.take() {
                            this.open_paths(paths, active, window, cx);
                        }
                    }
                    FinishAction::Open => this.prompt_open(window, cx),
                    FinishAction::Clone => dialogs::open_clone(cx.entity().downgrade(), window, cx),
                    FinishAction::Init => this.prompt_init(window, cx),
                    FinishAction::OpenRecent(path) => {
                        this.open_path(path, RepositorySource::Recent, window, cx)
                    }
                }
                // After "Skip setup" nobody has seen the Privacy switch yet.
                // Deferred because the notice updates this same window.
                cx.defer(crate::telemetry::show_notice);
                cx.notify();
            },
        ));
        self.onboarding = Some(onboarding);
        cx.notify();
    }

    /// Remembers the window frame for the next launch, once moving or
    /// resizing pauses.
    fn save_placement(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (bounds, maximized) = match window.window_bounds() {
            WindowBounds::Windowed(bounds) => (bounds, false),
            WindowBounds::Maximized(bounds) => (bounds, true),
            WindowBounds::Fullscreen(bounds) => (bounds, false),
        };
        let placement = WindowPlacement {
            x: f32::from(bounds.origin.x),
            y: f32::from(bounds.origin.y),
            width: f32::from(bounds.size.width),
            height: f32::from(bounds.size.height),
            maximized,
        };
        self.placement_task = cx.spawn(async move |_, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(500))
                .await;
            cx.update(|cx| {
                AppServices::update_state(cx, |state| state.window_placement = Some(placement))
            });
        });
    }

    fn active_project(&self) -> Option<&OpenProject> {
        self.active.and_then(|ix| self.projects.get(ix))
    }

    pub fn repository(&self) -> Option<&Entity<Repository>> {
        self.active_project().map(|project| &project.repository)
    }

    pub fn github(&self) -> Option<&Entity<GitHubRepository>> {
        self.active_project().map(|project| &project.github)
    }

    #[cfg(test)]
    pub(crate) fn conflict_view(&self) -> Option<&Entity<ConflictView>> {
        self.active_project().map(|project| &project.conflict)
    }

    #[cfg(test)]
    pub(crate) fn graph_view(&self) -> Option<&Entity<GraphView>> {
        self.active_project().map(|project| &project.graph)
    }

    #[cfg(test)]
    pub(crate) fn tab_count(&self) -> usize {
        self.projects.len()
    }

    #[cfg(test)]
    pub(crate) fn tab_repositories(&self) -> Vec<Entity<Repository>> {
        self.projects
            .iter()
            .map(|project| project.repository.clone())
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn tab_githubs(&self) -> Vec<Entity<GitHubRepository>> {
        self.projects
            .iter()
            .map(|project| project.github.clone())
            .collect()
    }

    /// The tab open for `workdir`.
    pub(crate) fn tab_for(&self, workdir: &Path, cx: &App) -> Option<Entity<Repository>> {
        self.projects
            .iter()
            .map(|project| &project.repository)
            .find(|repository| repository.read(cx).workdir() == workdir)
            .cloned()
    }

    /// The tab for `location`, added without showing it when there is none,
    /// for a request from the `ryft` command line.
    pub(crate) fn cli_repository(
        &mut self,
        location: RepoLocation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<Repository> {
        let ix =
            self.install_repository(location, false, RepositorySource::CommandLine, window, cx);
        self.projects[ix].repository.clone()
    }

    pub(crate) fn show_repository(
        &mut self,
        repository: &Entity<Repository>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(ix) = self
            .projects
            .iter()
            .position(|project| project.repository == *repository)
        {
            self.activate_tab(ix, window, cx);
        }
    }

    /// Opens `path` in a new tab, or shows the tab it is already open in.
    pub fn open_path(
        &mut self,
        path: PathBuf,
        source: RepositorySource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_paths(vec![(path, source)], Some(0), window, cx)
    }

    /// Opens a tab for each of `paths` in order and shows the one for
    /// `paths[active]`, or else the first that opened. The source of each
    /// is how it was opened, for telemetry.
    pub fn open_paths(
        &mut self,
        paths: Vec<(PathBuf, RepositorySource)>,
        active: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let generation = self.tabs_generation;
        let discovery = cx.background_spawn(async move {
            paths
                .into_iter()
                .map(|(path, source)| (ryft_git::discover_repository(&path), source))
                .collect::<Vec<_>>()
        });
        cx.spawn_in(window, async move |this, cx| {
            let results = discovery.await;
            this.update_in(cx, |this, window, cx| {
                if this.tabs_generation != generation {
                    return;
                }
                let mut shown = None;
                let mut first = None;
                for (position, (result, source)) in results.into_iter().enumerate() {
                    match result {
                        Ok(location) => {
                            let ix = this.install_repository(location, false, source, window, cx);
                            first.get_or_insert(ix);
                            if Some(position) == active {
                                shown = Some(ix);
                            }
                        }
                        Err(error) => {
                            crate::telemetry::error_shown(
                                ErrorArea::OpenRepository,
                                Some(error.telemetry_kind()),
                                cx,
                            );
                            window.push_notification(
                                Notification::error(error.to_string())
                                    .title("Couldn't open repository"),
                                cx,
                            )
                        }
                    }
                }
                if let Some(ix) = shown.or(first) {
                    this.activate_tab(ix, window, cx);
                }
            })
            .log_err();
        })
        .detach();
    }

    /// Adds a tab for `location` and returns its index; a repository that is
    /// already open keeps its tab.
    fn install_repository(
        &mut self,
        location: RepoLocation,
        activate: bool,
        source: RepositorySource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> usize {
        if let Some(ix) = self
            .projects
            .iter()
            .position(|project| project.repository.read(cx).workdir() == location.workdir)
        {
            if activate {
                self.activate_tab(ix, window, cx);
            }
            return ix;
        }
        let workdir = location.workdir.clone();
        let repository = cx.new(|cx| {
            let mut repository = Repository::new(location, cx);
            repository.set_open_source(source);
            repository
        });
        let github = cx.new(|cx| GitHubRepository::new(repository.clone(), cx));
        let log_view = cx.new(|cx| LogView::new(github.clone(), cx));
        let file_view = cx.new(|cx| FileView::new(repository.clone(), cx));
        let sidebar = cx.new(|cx| Sidebar::new(repository.clone(), github.clone(), window, cx));
        let graph = cx.new(|cx| GraphView::new(repository.clone(), github.clone(), window, cx));
        let detail = cx.new(|cx| DetailPanel::new(repository.clone(), github.clone(), window, cx));
        let diff = cx.new(|cx| DiffView::new(repository.clone(), github.clone(), cx));
        let conflict = cx.new(|cx| ConflictView::new(repository.clone(), window, cx));
        let workspace = cx.entity().downgrade();
        let branch_picker =
            cx.new(|cx| ListState::new(BranchPicker::new(workspace), window, cx).searchable(true));
        let subscriptions = vec![
            cx.observe(&repository, |this, repository, cx| {
                let project = this
                    .projects
                    .iter()
                    .find(|project| project.repository == repository);
                if let (Some(project), Some(snapshot)) =
                    (project, repository.read(cx).snapshot().cloned())
                {
                    project.branch_picker.update(cx, |picker, cx| {
                        picker.delegate_mut().set_snapshot(&snapshot);
                        cx.notify();
                    });
                }
                this.load_hidden_tabs(cx);
                cx.notify()
            }),
            cx.subscribe_in(
                &graph,
                window,
                |this, graph, event: &GraphViewEvent, window, cx| match event {
                    GraphViewEvent::FocusDetails => {
                        if let Some(project) =
                            this.projects.iter().find(|project| project.graph == *graph)
                        {
                            let focus = project.detail.read(cx).focus_handle().clone();
                            focus.focus(window, cx);
                        }
                    }
                },
            ),
            cx.subscribe_in(
                &repository,
                window,
                |this, repository, event, window, cx| {
                    this.on_repository_event(repository, event, window, cx)
                },
            ),
            cx.subscribe_in(
                &github,
                window,
                |this, github, event: &GitHubEvent, window, cx| {
                    let prefix = this
                        .projects
                        .iter()
                        .position(|project| project.github == *github)
                        .filter(|ix| Some(*ix) != this.active)
                        .map(|ix| format!("{}: ", this.projects[ix].repository.read(cx).name()))
                        .unwrap_or_default();
                    match event {
                        GitHubEvent::Notice(message) => window.push_notification(
                            Notification::success(format!("{prefix}{message}")),
                            cx,
                        ),
                        GitHubEvent::Failed { title, message } => {
                            crate::telemetry::error_shown(ErrorArea::Github, None, cx);
                            window.push_notification(
                                Notification::error(message.clone())
                                    .title(format!("{prefix}{title}"))
                                    .autohide(false),
                                cx,
                            )
                        }
                    }
                },
            ),
        ];
        self.projects.push(OpenProject {
            repository,
            sidebar,
            graph,
            detail,
            diff,
            conflict,
            branch_picker,
            github,
            log_view,
            file_view,
            _subscriptions: subscriptions,
        });
        let ix = self.projects.len() - 1;
        let now = chrono::Utc::now().timestamp();
        self.warn_if_lfs_missing(workdir.clone(), window, cx);
        AppServices::update_state(cx, |state| {
            let services_profile = state.active_profile_id.clone().unwrap_or_default();
            state.push_recent(&services_profile, workdir, now);
        });
        if activate {
            self.activate_tab(ix, window, cx);
        } else {
            self.save_tabs(cx);
        }
        cx.notify();
        ix
    }

    /// Shows tab `ix` and focuses its graph. Only the shown tab is watched
    /// and polls GitHub; the one it replaces stops.
    fn activate_tab(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(project) = self.projects.get(ix) else {
            return;
        };
        let (repository, github) = (project.repository.clone(), project.github.clone());
        let graph_focus = project.graph.read(cx).focus_handle().clone();
        if let Some(previous) = self
            .active
            .filter(|active| *active != ix)
            .and_then(|active| self.projects.get(active))
        {
            previous
                .repository
                .update(cx, |repository, _| repository.hide());
            previous.github.update(cx, |github, _| github.hide());
        }
        self.active = Some(ix);
        ryft_telemetry::counters::count_repository_shown();
        repository.update(cx, |repository, cx| repository.show(cx));
        github.update(cx, |github, cx| github.show(cx));
        window.set_window_title(&format!("{} — Ryft", repository.read(cx).name()));
        graph_focus.focus(window, cx);
        self.save_tabs(cx);
        self.load_hidden_tabs(cx);
        cx.notify();
    }

    /// Reads hidden tabs one at a time once the shown tab's history is
    /// ready: restoring many tabs doesn't hold up the one in front, and
    /// switching to the others later needs only a refresh. One at a time
    /// leaves the other cores to the shown tab's scrolling and diffs.
    fn load_hidden_tabs(&mut self, cx: &mut Context<Self>) {
        if self
            .repository()
            .is_some_and(|repository| !repository.read(cx).is_loaded())
        {
            return;
        }
        let mut loading = self
            .projects
            .iter()
            .filter(|project| project.repository.read(cx).is_loading())
            .count();
        for project in &self.projects {
            if loading >= HIDDEN_TAB_LOADS {
                break;
            }
            if !project.repository.read(cx).load_started() {
                project
                    .repository
                    .update(cx, |repository, cx| repository.load_in_background(cx));
                loading += 1;
            }
        }
    }

    /// Closes tab `ix` unless an operation runs in it, since closing would
    /// drop the operation's task.
    fn close_tab(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(project) = self.projects.get(ix) else {
            return;
        };
        let repository = project.repository.read(cx);
        if let Some(operation) = repository.operation() {
            window.push_notification(
                Notification::warning(format!(
                    "Wait for {} to finish before closing {}.",
                    operation.label,
                    repository.name()
                )),
                cx,
            );
            return;
        }
        self.projects.remove(ix);
        self.active = match self.active {
            Some(active) if active == ix => {
                (!self.projects.is_empty()).then(|| ix.min(self.projects.len() - 1))
            }
            Some(active) if active > ix => Some(active - 1),
            active => active,
        };
        match self.active {
            Some(active) => self.activate_tab(active, window, cx),
            None => {
                window.set_window_title("Ryft");
                self.focus_handle.focus(window, cx);
                self.save_tabs(cx);
                cx.notify();
            }
        }
    }

    /// Shows the tab after (`step` 1) or before (`step` -1) the active one,
    /// wrapping around.
    fn step_tab(&mut self, step: isize, window: &mut Window, cx: &mut Context<Self>) {
        let count = self.projects.len();
        if count == 0 {
            return;
        }
        let next = match self.active {
            Some(active) => (active as isize + step).rem_euclid(count as isize) as usize,
            None if step < 0 => count - 1,
            None => 0,
        };
        self.activate_tab(next, window, cx);
    }

    /// Remembers the open tabs as the profile's, for the next launch and the
    /// next switch to the profile.
    fn save_tabs(&self, cx: &mut Context<Self>) {
        let repositories: Vec<PathBuf> = self
            .projects
            .iter()
            .map(|project| project.repository.read(cx).workdir().to_path_buf())
            .collect();
        let active = self.active.and_then(|ix| repositories.get(ix).cloned());
        let profile_id = self.profile_id.clone();
        AppServices::update_state(cx, |state| {
            state.open_tabs.insert(
                profile_id,
                OpenTabs {
                    repositories,
                    active,
                },
            );
        });
    }

    /// Replaces the open tabs with the ones the now active profile had open,
    /// which were saved as it left them.
    fn show_profile_tabs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.tabs_generation += 1;
        let (paths, active) = saved_tabs(&AppServices::global(cx).state, &self.profile_id);
        let restored = paths
            .into_iter()
            .map(|path| (path, RepositorySource::Restored))
            .collect();
        let tabs = (restored, active);
        if self.onboarding.is_some() || self.sign_in.is_some() {
            self.pending_startup = Some(tabs);
            return;
        }
        self.projects.clear();
        self.active = None;
        window.set_window_title("Ryft");
        self.focus_handle.focus(window, cx);
        let (paths, active) = tabs;
        if !paths.is_empty() {
            self.open_paths(paths, active, window, cx);
        }
        cx.notify();
    }

    /// Why switching profiles has to wait: an operation runs in a tab, and
    /// closing the tab would drop it.
    pub fn switch_blocker(&self, cx: &App) -> Option<String> {
        self.projects.iter().find_map(|project| {
            let repository = project.repository.read(cx);
            repository.operation().map(|operation| {
                format!(
                    "Wait for {} to finish in {} before switching profiles.",
                    operation.label,
                    repository.name()
                )
            })
        })
    }

    /// Large files of a repository that uses Git LFS stay pointer files
    /// without `git lfs`, which looks like corruption unless explained.
    fn warn_if_lfs_missing(&self, workdir: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let uses_lfs = cx.background_spawn(async move { ryft_git::uses_lfs(&workdir) });
        cx.spawn_in(window, async move |_, cx| {
            if !uses_lfs.await {
                return;
            }
            // At launch the repository can open before git detection finishes.
            while matches!(
                cx.update(|_, cx| {
                    let services = AppServices::global(cx);
                    services.git.is_none() && services.git_error.is_none()
                }),
                Ok(true)
            ) {
                cx.background_executor()
                    .timer(Duration::from_millis(100))
                    .await;
            }
            cx.update(|window, cx| {
                let services = AppServices::global(cx);
                if services.git.is_none() || services.git_lfs.is_some() {
                    return;
                }
                window.push_notification(
                    Notification::warning(
                        "This repository uses Git LFS, but Git LFS isn't installed, so large files stay as pointers.",
                    )
                    .title("Git LFS missing")
                    .action(|_, _, cx| {
                        Button::new("notification-install-lfs")
                            .small()
                            .outline()
                            .label("Download Git LFS")
                            .on_click(cx.listener(|notification, _, window, cx| {
                                cx.open_url("https://git-lfs.com");
                                notification.dismiss(window, cx);
                            }))
                    }),
                    cx,
                );
            })
            .log_err();
        })
        .detach();
    }

    fn on_repository_event(
        &mut self,
        emitter: &Entity<Repository>,
        event: &RepositoryEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let emitter_ix = self
            .projects
            .iter()
            .position(|project| project.repository == *emitter);
        // Messages from a tab that isn't shown name their repository.
        let background = emitter_ix != self.active;
        let prefix = if background {
            format!("{}: ", emitter.read(cx).name())
        } else {
            String::new()
        };
        match event {
            RepositoryEvent::OperationSucceeded { message, action } => {
                // Undo and Redo act on the shown tab.
                let action = action
                    .clone()
                    .filter(|action| !background || matches!(action, SuccessAction::Open(_)));
                window.push_notification(
                    success_notification(format!("{prefix}{message}").into(), action),
                    cx,
                );
            }
            #[cfg(feature = "compose-commits-preview")]
            RepositoryEvent::Composed { outcome, action } => {
                let action = action.clone().filter(|_| !background);
                window.push_notification(
                    success_notification(
                        format!("{prefix}Created {} commits", outcome.commits.len()).into(),
                        action,
                    ),
                    cx,
                );
                crate::commit_composer::show_outcome(outcome.clone(), window, cx);
            }
            RepositoryEvent::Warning(message) => {
                window.push_notification(Notification::warning(format!("{prefix}{message}")), cx);
            }
            RepositoryEvent::OperationFailed { label, error } => {
                push_failure(format!("{prefix}{label}").into(), error, window, cx);
            }
            RepositoryEvent::NeedsDecision(decision) => {
                if let Some(ix) = emitter_ix
                    && background
                {
                    self.activate_tab(ix, window, cx);
                }
                let repository = emitter.clone();
                match decision {
                    Decision::StashAndSwitch(target) => {
                        dialogs::confirm_stash_and_switch(repository, target.clone(), window, cx)
                    }
                    Decision::ForceDeleteBranch(name) => {
                        dialogs::confirm_force_delete_branch(repository, name.clone(), window, cx)
                    }
                    Decision::ForceRemoveWorktree(path) => dialogs::confirm_operation(
                        repository,
                        dialogs::Confirmation::new(
                            format!(
                                "Remove {} with its uncommitted changes?",
                                ryft_git::folder_name(path)
                            ),
                            "Remove",
                        )
                        .danger(),
                        Operation::RemoveWorktree {
                            path: path.clone(),
                            force: true,
                        },
                        window,
                        cx,
                    ),
                }
            }
        }
    }

    fn prompt_open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Open".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(result) = paths.await else {
                return;
            };
            match result {
                Ok(Some(paths)) => {
                    if let Some(path) = paths.into_iter().next() {
                        this.update_in(cx, |this, window, cx| {
                            this.open_path(path, RepositorySource::OpenDialog, window, cx)
                        })
                        .log_err();
                    }
                }
                Ok(None) => {}
                Err(error) => {
                    this.update_in(cx, |_, window, cx| {
                        window.push_notification(
                            Notification::error(error.to_string())
                                .title("Couldn't open repository"),
                            cx,
                        );
                    })
                    .log_err();
                }
            }
        })
        .detach();
    }

    fn remove_recent(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        AppServices::update_state(cx, |state| {
            if let Some(profile_id) = state.active_profile_id.clone() {
                state.remove_recent(&profile_id, &path);
            }
        });
    }

    fn toggle_sidebar(&mut self, cx: &mut Context<Self>) {
        self.sidebar_visible = !self.sidebar_visible;
        cx.notify();
    }

    /// Shows the welcome screen with the recent repositories; the tabs stay
    /// open.
    fn show_home(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(project) = self.active_project() {
            project
                .repository
                .update(cx, |repository, _| repository.hide());
            project.github.update(cx, |github, _| github.hide());
        }
        self.active = None;
        window.set_window_title("Ryft");
        self.focus_handle.focus(window, cx);
        self.save_tabs(cx);
        cx.notify();
    }

    fn render_title_bar(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let compact = window.viewport_size().width < px(COMPACT_TITLE_BAR_WIDTH);
        let name_max_width = if compact {
            COMPACT_TITLE_BAR_NAME_MAX_WIDTH
        } else {
            TITLE_BAR_NAME_MAX_WIDTH
        };
        let title: SharedString = self
            .repository()
            .map(|repository| repository.read(cx).name())
            .unwrap_or_else(|| "Ryft".into());
        let title_key = self
            .repository()
            .map(|repository| repository.read(cx).workdir().display().to_string())
            .unwrap_or_default();
        let busy = self.cloning.is_some()
            || self
                .repository()
                .is_some_and(|repository| repository.read(cx).operation().is_some());
        // The text variant has no hover or pressed background; it has no
        // padding either, so the mark's box is set here. Its height is in
        // pixels like the mark: a button clips its content, and a rem height
        // (`h_6` is 19.5px at the default text size) is lower than the mark.
        let home_button = Button::new("title-home")
            .text()
            .h(px(24.))
            .px_1p5()
            .child(brand::title_mark(title_key, busy, px(20.)))
            .disabled(self.active.is_none())
            .tooltip("Home")
            .on_click(cx.listener(|this, _, window, cx| this.show_home(window, cx)));
        let repository_switcher = self
            .render_repository_switcher(title, name_max_width, cx)
            .into_any_element();
        let branch_button = self
            .active_project()
            .map(|project| self.render_branch_button(project, name_max_width, cx));
        let network_buttons = self
            .active_project()
            .map(|project| self.render_network_buttons(project, compact, cx));
        let search = self
            .active_project()
            .map(|project| project.graph.read(cx).render_search(cx));
        h_flex()
            .size_full()
            .pr_3()
            .gap_3()
            .child(
                h_flex().flex_1().child(
                    title_bar_controls()
                        .gap_2()
                        .child(home_button)
                        .child(repository_switcher)
                        .when_some(branch_button, |this, button| this.child(button)),
                ),
            )
            // The search field is 360 px wide and gives up to 160 px of it
            // when the bar runs out of room.
            .when_some(search, |this, search| {
                this.child(
                    title_bar_controls()
                        .flex_basis(px(360.))
                        .min_w(px(200.))
                        .child(search),
                )
            })
            .child(
                h_flex().flex_1().justify_end().child(
                    title_bar_controls()
                        .gap_3()
                        .children(network_buttons)
                        .child(self.render_profile_switcher(cx))
                        .child(
                            Button::new("title-settings")
                                .ghost()
                                .small()
                                .icon(gpui_kit::assets::IconName::Settings)
                                .tooltip_with_action("Settings", &OpenSettings, None)
                                .on_click(|_, window, cx| {
                                    window.dispatch_action(Box::new(OpenSettings), cx)
                                }),
                        ),
                ),
            )
    }

    fn render_network_buttons(
        &self,
        project: &OpenProject,
        compact: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let repository = project.repository.read(cx);
        let running = repository
            .operation()
            .map(|operation| operation.label.clone());
        let is_running = |label: &str| running.as_ref().is_some_and(|running| running == label);
        let busy = running.is_some();
        let can_pull = repository
            .snapshot()
            .is_some_and(|snapshot| matches!(snapshot.head, HeadState::Branch { .. }));
        let pull_mode = AppServices::global(cx).settings.pull_mode;
        let stash_count = repository
            .snapshot()
            .map_or(0, |snapshot| snapshot.stashes.len());
        let status = repository.status();
        let has_changes = !status.staged.is_empty() || !status.unstaged.is_empty();
        let focus = self.focus_handle.clone();
        h_flex()
            .gap_1()
            .items_center()
            .p_0p5()
            .rounded(cx.theme().radius)
            .bg(cx.theme().secondary)
            .child(
                Button::new("fetch-button")
                    .ghost()
                    .small()
                    .icon(gpui_kit::assets::IconName::CloudDownload)
                    .when(!compact, |button| button.label("Fetch"))
                    .loading(is_running("Fetch"))
                    .disabled(busy)
                    .tooltip_with_action("Fetch all remotes", &crate::Fetch, Some("Workspace"))
                    .on_click(cx.listener(|this, _, _, cx| this.fetch(cx))),
            )
            .child(
                h_flex()
                    .child(
                        Button::new("pull-button")
                            .ghost()
                            .small()
                            .icon(gpui_kit::assets::IconName::ArrowDownToLine)
                            .when(!compact, |button| button.label("Pull"))
                            .loading(is_running("Pull"))
                            .disabled(!can_pull || busy)
                            .tooltip_with_action(
                                "Pull the current branch",
                                &crate::Pull,
                                Some("Workspace"),
                            )
                            .on_click(
                                cx.listener(|this, _, window, cx| this.pull(None, window, cx)),
                            ),
                    )
                    .child(
                        Button::new("pull-mode-button")
                            .ghost()
                            .xsmall()
                            .icon(gpui_kit::assets::IconName::ChevronDown)
                            .disabled(!can_pull || busy)
                            .tooltip("Pull mode")
                            .dropdown_menu(move |menu, _, _| {
                                let item =
                                    |menu: PopupMenu, label: &'static str, mode: PullMode| {
                                        menu.menu_with_check(
                                            label,
                                            pull_mode == mode,
                                            Box::new(crate::PullWithMode { mode }),
                                        )
                                    };
                                let menu = menu.action_context(focus.clone());
                                let menu = item(
                                    menu,
                                    "Fast-forward if possible",
                                    PullMode::FastForwardIfPossible,
                                );
                                let menu =
                                    item(menu, "Fast-forward only", PullMode::FastForwardOnly);
                                item(menu, "Rebase", PullMode::Rebase)
                            }),
                    ),
            )
            .child(
                h_flex()
                    .child(
                        Button::new("push-button")
                            .ghost()
                            .small()
                            .icon(gpui_kit::assets::IconName::ArrowUpFromLine)
                            .when(!compact, |button| button.label("Push"))
                            .loading(is_running("Push") || is_running("Force push"))
                            .disabled(busy)
                            .tooltip_with_action(
                                "Push the current branch",
                                &crate::Push,
                                Some("Workspace"),
                            )
                            .on_click(
                                cx.listener(|this, _, window, cx| this.push(None, window, cx)),
                            ),
                    )
                    .child({
                        let focus = self.focus_handle.clone();
                        Button::new("push-mode-button")
                            .ghost()
                            .xsmall()
                            .icon(gpui_kit::assets::IconName::ChevronDown)
                            .disabled(!can_pull || busy)
                            .tooltip("More push options")
                            .dropdown_menu(move |menu, _, _| {
                                menu.action_context(focus.clone()).menu(
                                    "Force Push with Lease…",
                                    Box::new(crate::ForcePushBranch { name: None }),
                                )
                            })
                    }),
            )
            .child(Separator::vertical().h(px(16.)))
            .child(
                Button::new("stash-button")
                    .ghost()
                    .small()
                    .icon(gpui_kit::assets::IconName::Archive)
                    .when(!compact, |button| button.label("Stash"))
                    .loading(is_running("Stash changes"))
                    .disabled(busy || !has_changes)
                    .tooltip_with_action("Stash changes", &crate::StashChanges, Some("Workspace"))
                    .on_click(cx.listener(|this, _, window, cx| this.open_stash(window, cx))),
            )
            .child(
                Button::new("pop-button")
                    .ghost()
                    .small()
                    .icon(gpui_kit::assets::IconName::ArchiveRestore)
                    .when(!compact, |button| button.label("Pop"))
                    .disabled(busy || stash_count == 0)
                    .tooltip("Pop the latest stash")
                    .on_click(cx.listener(|this, _, _, cx| this.pop_stash(cx))),
            )
            .into_any_element()
    }

    fn render_profile_switcher(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let services = AppServices::global(cx);
        let active = services.active_profile().clone();
        let profiles: Vec<(SharedString, SharedString)> = services
            .profiles
            .profiles
            .iter()
            .map(|profile| {
                let label = match &profile.github {
                    Some(account) => format!("{} (@{})", profile.name, account.login),
                    None => profile.name.clone(),
                };
                (profile.id.clone().into(), label.into())
            })
            .collect();
        let focus = self.focus_handle.clone();
        let active_id = active.id.clone();
        let signed_in = active.github.is_some();
        Button::new("profile-switcher")
            .ghost()
            .small()
            .child(
                h_flex()
                    .gap_1p5()
                    .child(github::profile_avatar(&active, px(16.), cx))
                    .child(active.name.clone()),
            )
            .dropdown_caret(true)
            .tooltip_with_action("Switch profile", &crate::SwitchProfile, Some("Workspace"))
            .dropdown_menu_with_anchor(gpui_kit::Anchor::TopRight, move |menu, _, _| {
                let mut menu = menu.action_context(focus.clone());
                for (id, name) in &profiles {
                    menu = menu.menu_with_check(
                        name.clone(),
                        id.as_ref() == active_id,
                        Box::new(crate::SwitchToProfile { id: id.clone() }),
                    );
                }
                menu = menu.separator();
                if !signed_in {
                    menu = menu.menu("Sign In to GitHub…", Box::new(crate::SignInToGitHub));
                }
                menu.menu("Manage Profiles…", Box::new(crate::ManageProfiles))
            })
    }

    /// Actions confirmed in the palette are dispatched from the workspace's
    /// focus, because the palette lives in the dialog layer outside it.
    fn open_command_palette(&mut self, query: &str, window: &mut Window, cx: &mut Context<Self>) {
        use gpui_kit::assets::IconName;
        let view = if query.starts_with("Repository: ") {
            View::RepositorySwitcher
        } else {
            View::CommandPalette
        };
        crate::telemetry::view_opened(view, cx);
        let mut entries: Vec<(SharedString, IconName, Box<dyn gpui_kit::Action>, bool)> = vec![
            (
                "Open Repository…".into(),
                IconName::FolderOpen,
                Box::new(OpenRepository),
                false,
            ),
            (
                "Clone Repository…".into(),
                IconName::CloudDownload,
                Box::new(CloneRepository),
                false,
            ),
            (
                "New Repository…".into(),
                IconName::FolderGit2,
                Box::new(InitRepository),
                false,
            ),
            (
                "Fetch".into(),
                IconName::CloudDownload,
                Box::new(crate::Fetch),
                false,
            ),
            (
                "Pull".into(),
                IconName::ArrowDownToLine,
                Box::new(crate::Pull),
                false,
            ),
            (
                "Push".into(),
                IconName::ArrowUpFromLine,
                Box::new(crate::Push),
                false,
            ),
            (
                "New Branch…".into(),
                IconName::GitBranchPlus,
                Box::new(crate::NewBranch),
                false,
            ),
            (
                "Stash Changes…".into(),
                IconName::Archive,
                Box::new(crate::StashChanges),
                false,
            ),
            (
                "Pop Stash".into(),
                IconName::ArchiveRestore,
                Box::new(crate::PopStash),
                false,
            ),
            (
                "Create Tag…".into(),
                IconName::Tag,
                Box::new(crate::CreateTagAt {
                    oid: SharedString::default(),
                }),
                false,
            ),
            (
                "Undo Last Commit".into(),
                IconName::Undo2,
                Box::new(crate::UndoLastCommit),
                false,
            ),
            (
                "Repository Settings…".into(),
                IconName::Settings2,
                Box::new(crate::RepositorySettings),
                false,
            ),
            (
                "Open in Terminal".into(),
                IconName::SquareTerminal,
                Box::new(crate::OpenInTerminal),
                false,
            ),
            (
                "Refresh".into(),
                IconName::RefreshCw,
                Box::new(crate::Refresh),
                false,
            ),
            (
                "Settings…".into(),
                IconName::Settings,
                Box::new(OpenSettings),
                false,
            ),
            (
                "Toggle Sidebar".into(),
                IconName::PanelLeft,
                Box::new(ToggleSidebar),
                false,
            ),
        ];
        if let Some(repository) = self.repository() {
            let repository = repository.read(cx);
            let mut history: Vec<(SharedString, IconName, Box<dyn gpui_kit::Action>, bool)> =
                Vec::new();
            if let Some(label) = repository.undo_label() {
                history.push((
                    format!("Undo {label}").into(),
                    IconName::Undo2,
                    Box::new(crate::UndoOperation),
                    false,
                ));
            }
            if let Some(label) = repository.redo_label() {
                history.push((
                    format!("Redo {label}").into(),
                    IconName::Redo2,
                    Box::new(crate::RedoOperation),
                    false,
                ));
            }
            entries.splice(0..0, history);
            if repository
                .snapshot()
                .is_some_and(|snapshot| !snapshot.submodules.is_empty())
            {
                entries.push((
                    "Update Submodules".into(),
                    IconName::Package,
                    Box::new(crate::UpdateSubmodules),
                    false,
                ));
            }
            entries.push((
                "New Worktree…".into(),
                IconName::FolderTree,
                Box::new(crate::NewWorktree {
                    branch: SharedString::default(),
                }),
                false,
            ));
            entries.push((
                "Recover from Reflog…".into(),
                IconName::GitBranchPlus,
                Box::new(crate::ShowReflog),
                false,
            ));
            if let Some(snapshot) = repository.snapshot() {
                let target = ryft_git::other_object_format(snapshot.object_format);
                entries.push((
                    format!(
                        "Convert Repository to {}…",
                        ryft_git::object_format_name(target)
                    )
                    .into(),
                    IconName::RefreshCw,
                    Box::new(crate::ConvertRepository),
                    false,
                ));
            }
            if AppServices::global(cx).git_lfs.is_some() {
                entries.push((
                    "Pull LFS Files".into(),
                    IconName::HardDriveDownload,
                    Box::new(crate::PullLfsFiles),
                    false,
                ));
            }
        }
        let services = AppServices::global(cx);
        let active_id = services.active_profile().id.clone();
        if self.active_project().is_some() {
            entries.push((
                "Create Pull Request…".into(),
                IconName::GitPullRequestArrow,
                Box::new(crate::CreatePullRequest {
                    branch: SharedString::default(),
                }),
                false,
            ));
        }
        if services.active_profile().github.is_none() {
            entries.push((
                "Sign In to GitHub…".into(),
                IconName::Github,
                Box::new(crate::SignInToGitHub),
                false,
            ));
        }
        for profile in &services.profiles.profiles {
            entries.push((
                format!("Profile: {}", profile.name).into(),
                IconName::UserRound,
                Box::new(crate::SwitchToProfile {
                    id: profile.id.clone().into(),
                }),
                profile.id == active_id,
            ));
        }
        let current = self
            .repository()
            .map(|repository| repository.read(cx).location().workdir.clone());
        for recent in services.state.recent_for(&active_id) {
            if !recent.path.exists() {
                continue;
            }
            entries.push((
                format!(
                    "Repository: {} — {}",
                    repository_name(&recent.path),
                    workdir_label(&recent.path)
                )
                .into(),
                IconName::FolderGit2,
                Box::new(crate::OpenRecentRepository {
                    path: recent.path.to_string_lossy().into_owned().into(),
                }),
                current.as_ref() == Some(&recent.path),
            ));
        }
        let entries = Rc::new(entries);
        let state = cx.new(|cx| CommandState::new(window, cx));
        if !query.is_empty() {
            state.update(cx, |state, cx| state.set_query(query, window, cx));
        }
        let focus = self.focus_handle.clone();
        let focused = Rc::new(std::cell::Cell::new(false));
        window.open_dialog(cx, move |dialog, window, cx| {
            if !focused.replace(true) {
                state.update(cx, |state, cx| state.focus(window, cx));
            }
            let items = entries.iter().map(|(label, icon, action, checked)| {
                let label = label.clone();
                let icon = *icon;
                let checked = *checked;
                let binding_action = action.boxed_clone();
                CommandItem::new()
                    .label(label.clone())
                    .child(move |window, cx| {
                        h_flex()
                            .w_full()
                            .gap_2()
                            .child(
                                Icon::new(icon)
                                    .small()
                                    .text_color(cx.theme().muted_foreground),
                            )
                            .child(Label::new(label.clone()).flex_1().min_w_0().truncate())
                            .when(checked, |this| {
                                this.child(Icon::new(IconName::Check).small())
                            })
                            .children(Kbd::binding_for_action(
                                &*binding_action,
                                Some("Workspace"),
                                window,
                            ))
                    })
            });
            let entries = entries.clone();
            let focus = focus.clone();
            dialog.w(px(560.)).child(
                PaletteCommand::new(&state)
                    .bordered(false)
                    .placeholder("Type a command or profile name")
                    .max_h(px(420.))
                    .items(items)
                    .on_confirm(move |index, window, cx| {
                        window.close_dialog(cx);
                        if let Some((_, _, action, _)) = entries.get(index.row) {
                            if let Some(name) = ActionName::new(action.name()) {
                                crate::telemetry::record(
                                    cx,
                                    ryft_telemetry::Event::ActionInvoked {
                                        action: name,
                                        source: ActionSource::CommandPalette,
                                    },
                                );
                            }
                            focus.dispatch_action(&**action, window, cx);
                        }
                    }),
            )
        });
    }

    pub fn choose_branch(
        &mut self,
        choice: BranchChoice,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match choice {
            BranchChoice::NewBranch => self.open_new_branch(None, None, window, cx),
            BranchChoice::Local { name, is_head } => {
                if !is_head {
                    self.run(Operation::Switch(SwitchTarget::Local(name.to_string())), cx);
                }
            }
            BranchChoice::Remote { remote, branch } => {
                self.checkout_remote(remote.to_string(), branch.to_string(), cx)
            }
        }
    }

    fn run(&self, operation: Operation, cx: &mut Context<Self>) {
        if let Some(repository) = self.repository() {
            repository.update(cx, |repository, cx| repository.run(operation, cx));
        }
    }

    fn fetch(&mut self, cx: &mut Context<Self>) {
        self.run(Operation::Fetch, cx);
    }

    fn pull(&mut self, mode: Option<PullMode>, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(mode) = mode {
            AppServices::update_settings(cx, |settings| settings.pull_mode = mode);
        }
        let Some(snapshot) = self
            .repository()
            .and_then(|repository| repository.read(cx).snapshot().cloned())
        else {
            return;
        };
        let HeadState::Branch { name, .. } = &snapshot.head else {
            return;
        };
        let strategy = match AppServices::global(cx).settings.pull_mode {
            PullMode::FastForwardIfPossible => PullStrategy::FastForwardIfPossible,
            PullMode::FastForwardOnly => PullStrategy::FastForwardOnly,
            PullMode::Rebase => PullStrategy::Rebase,
        };
        if snapshot.head_upstream().is_some() {
            self.run(Operation::Pull(strategy), cx);
            return;
        }
        // A branch whose first push failed has no upstream yet, though the
        // remote may already have a branch of its name to pull first.
        match pull_source(&snapshot, name) {
            Some((remote, branch)) => self.run(
                Operation::PullFrom {
                    remote,
                    branch,
                    strategy,
                    allow_unrelated: false,
                },
                cx,
            ),
            None => window.push_notification(
                Notification::error(format!("{name} has no upstream branch.")).title("Pull"),
                cx,
            ),
        }
    }

    /// Merges the remote branch the current branch pulls from although the
    /// two share no history, such as a new local repository and a remote
    /// created with a README.
    fn combine_histories(&mut self, cx: &mut Context<Self>) {
        let Some(snapshot) = self
            .repository()
            .and_then(|repository| repository.read(cx).snapshot().cloned())
        else {
            return;
        };
        let Some(name) = snapshot.head_branch() else {
            return;
        };
        let source = match snapshot.head_upstream() {
            Some(upstream) => Some((upstream.remote.clone(), upstream.branch.clone())),
            None => pull_source(&snapshot, name),
        };
        if let Some((remote, branch)) = source {
            self.run(
                Operation::PullFrom {
                    remote,
                    branch,
                    strategy: PullStrategy::FastForwardIfPossible,
                    allow_unrelated: true,
                },
                cx,
            );
        }
    }

    /// Asks to convert the repository to the other object format, or says
    /// why it can't be.
    fn convert_repository(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(repository) = self.repository().cloned() else {
            return;
        };
        let location = repository.read(cx).location().clone();
        let check = cx.background_spawn(async move { ryft_git::check_conversion(&location) });
        cx.spawn_in(window, async move |_, cx| {
            let check = check.await;
            cx.update(|window, cx| {
                let check = match check {
                    Ok(check) => check,
                    Err(error) => {
                        window.push_notification(
                            Notification::error(error.to_string()).title("Convert Repository"),
                            cx,
                        );
                        return;
                    }
                };
                let target = ryft_git::object_format_name(check.target);
                if let Some(refusal) = check.refusal {
                    window.push_notification(
                        Notification::error(refusal).title(format!("Convert to {target}")),
                        cx,
                    );
                    return;
                }
                dialogs::confirm(
                    dialogs::Confirmation::new(
                        format!("Convert this repository to {target}?"),
                        "Convert",
                    )
                    .danger()
                    .description(conversion_description(&check)),
                    move |_, cx| {
                        let target = check.target;
                        repository.update(cx, |repository, cx| {
                            repository.run(Operation::ConvertObjectFormat(target), cx)
                        });
                    },
                    window,
                    cx,
                );
            })
            .log_err();
        })
        .detach();
    }

    /// Pushes `branch` (HEAD's branch when `None`) to its upstream, or
    /// publishes it when it has none.
    fn push(&mut self, branch: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(repository) = self.repository().cloned() else {
            return;
        };
        let Some(snapshot) = repository.read(cx).snapshot().cloned() else {
            return;
        };
        let name = match (branch, &snapshot.head) {
            (Some(name), _) => name,
            (None, HeadState::Branch { name, .. }) => name.clone(),
            (None, HeadState::Unborn { .. }) => {
                window.push_notification(
                    Notification::error("Commit something before pushing.").title("Push"),
                    cx,
                );
                return;
            }
            (None, HeadState::Detached { .. }) => {
                window.push_notification(
                    Notification::error("Check out a branch to push it.").title("Push"),
                    cx,
                );
                return;
            }
        };
        let upstream = snapshot
            .local_branch(&name)
            .and_then(|branch| branch.upstream.clone());
        if let Some(upstream) = upstream {
            self.run(
                Operation::Push {
                    remote: upstream.remote,
                    local_branch: name,
                    remote_branch: upstream.branch,
                    set_upstream: false,
                    expected_local: None,
                },
                cx,
            );
            return;
        }
        match snapshot.remotes.as_slice() {
            [] => window.push_notification(
                Notification::error("No remote configured. Add one in Repository Settings.")
                    .title("Push"),
                cx,
            ),
            [remote] => self.run(
                Operation::Push {
                    remote: remote.name.clone(),
                    local_branch: name.clone(),
                    remote_branch: name,
                    set_upstream: true,
                    expected_local: None,
                },
                cx,
            ),
            remotes => {
                let names = remotes
                    .iter()
                    .map(|remote| SharedString::from(remote.name.clone()))
                    .collect();
                dialogs::choose_push_remote(repository, name, names, window, cx);
            }
        }
    }

    /// Asks to replace the upstream of `branch` (HEAD's branch when `None`)
    /// with its local tip, after listing the commits the remote branch would
    /// lose. Both tips are fixed here: the push uses them, not the branches.
    fn force_push(&mut self, branch: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        const TITLE: &str = "Force Push";
        let Some(repository) = self.repository().cloned() else {
            return;
        };
        let Some(snapshot) = repository.read(cx).snapshot().cloned() else {
            return;
        };
        let refuse = |message: String, window: &mut Window, cx: &mut Context<Self>| {
            window.push_notification(Notification::warning(message).title(TITLE), cx);
        };
        let name = match (branch, &snapshot.head) {
            (Some(name), _) => name,
            (None, HeadState::Branch { name, .. }) => name.clone(),
            (None, HeadState::Unborn { .. }) => {
                return refuse("Commit something before pushing.".into(), window, cx);
            }
            (None, HeadState::Detached { .. }) => {
                return refuse("Check out a branch to push it.".into(), window, cx);
            }
        };
        let Some(local) = snapshot.local_branch(&name).cloned() else {
            return refuse(format!("There's no local branch {name}."), window, cx);
        };
        let workdir = repository.read(cx).workdir().to_path_buf();
        let Some(upstream) = local.upstream else {
            // The snapshot leaves out an upstream whose remote branch was
            // never fetched.
            let configured = cx.background_spawn({
                let name = name.clone();
                async move { ryft_git::upstream_is_configured(&workdir, &name) }
            });
            cx.spawn_in(window, async move |this, cx| {
                let configured = configured.await;
                this.update_in(cx, |this, window, cx| {
                    if this.repository() != Some(&repository) {
                        return;
                    }
                    let message = match configured {
                        Ok(true) => format!(
                            "Ryft doesn't know where the upstream of {name} is yet. Fetch first, then review the force push."
                        ),
                        Ok(false) => {
                            format!("{name} has no upstream branch. Use Push to publish it.")
                        }
                        Err(error) => error.to_string(),
                    };
                    window.push_notification(Notification::warning(message).title(TITLE), cx);
                })
                .log_err();
            })
            .detach();
            return;
        };
        let target = format!("{}/{}", upstream.remote, upstream.branch);
        if !snapshot
            .remotes
            .iter()
            .any(|remote| remote.name == upstream.remote)
        {
            return refuse(
                format!(
                    "The upstream of {name} isn't on a configured remote, so Ryft can't force-push it."
                ),
                window,
                cx,
            );
        }
        if local.oid == upstream.oid {
            return refuse(
                format!("{name} already matches {target}. There's nothing to push."),
                window,
                cx,
            );
        }
        let (expected_local, expected_remote) = (local.oid, upstream.oid);
        let preview = cx.background_spawn(async move {
            ryft_git::force_push_preview(&workdir, expected_local, expected_remote)
        });
        cx.spawn_in(window, async move |this, cx| {
            let preview = preview.await;
            this.update_in(cx, |this, window, cx| {
                // A preview that arrives after the user moved to another tab
                // doesn't open over it.
                if this.repository() != Some(&repository) {
                    return;
                }
                let commits = match preview {
                    Ok(commits) => commits,
                    Err(error) => {
                        window.push_notification(
                            Notification::error(format!(
                                "Ryft couldn't list the commits the force push replaces: {error}"
                            ))
                            .title(TITLE),
                            cx,
                        );
                        return;
                    }
                };
                if commits.is_empty() {
                    window.push_notification(
                        Notification::warning(format!(
                            "Pushing {name} drops no commits from {target}, so a normal push is enough. Use Push instead."
                        ))
                        .title(TITLE),
                        cx,
                    );
                    return;
                }
                let mut listing: Vec<String> = commits
                    .iter()
                    .take(ryft_git::FORCE_PUSH_PREVIEW_COMMITS)
                    .map(|commit| format!("{} {}", short_sha(commit.oid), commit.summary))
                    .collect();
                if commits.len() > ryft_git::FORCE_PUSH_PREVIEW_COMMITS {
                    listing.push("and more".to_string());
                }
                let confirmation = dialogs::Confirmation::new(
                    format!("Force push {name} to {target}?"),
                    "Force Push",
                )
                .description(format!(
                    "{name} at {} replaces {target} at {}. These commits will no longer be on {target}:\n{}\n\nGit refuses the push if {target} moved away from {} on the remote.",
                    short_sha(expected_local),
                    short_sha(expected_remote),
                    listing.join("\n"),
                    short_sha(expected_remote),
                ))
                .danger();
                let operation = Operation::PushWithLease {
                    remote: upstream.remote,
                    local_branch: name,
                    remote_branch: upstream.branch,
                    expected_local,
                    expected_remote,
                };
                dialogs::confirm_operation(repository, confirmation, operation, window, cx);
            })
            .log_err();
        })
        .detach();
    }

    pub fn start_clone(
        &mut self,
        url: String,
        parent: PathBuf,
        name: String,
        from_github_list: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.cloning.is_some() {
            window.push_notification(
                Notification::warning("Wait for the current clone to finish"),
                cx,
            );
            return;
        }
        let services = AppServices::global(cx);
        let Some(git) = services.git.clone() else {
            let message = services
                .git_error
                .clone()
                .unwrap_or_else(|| "Git isn't available yet.".to_string());
            crate::telemetry::error_shown(ErrorArea::Clone, Some("git_not_found"), cx);
            window.push_notification(Notification::error(message).title("Clone failed"), cx);
            return;
        };
        let profile = services.active_profile().clone();
        let tokens = github::GitHubTokens::for_app(cx);
        let github_sign_in = github::github_sign_in(&profile, &url);
        let askpass = services.askpass.clone();
        let signing_tools = services.signing_tools.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let label: SharedString = format!("Cloning {name}").into();
        let hosting = Hosting::from_remote_url(&url);
        let clone_started = Instant::now();
        self.cloning = Some(CloneState {
            label: label.clone(),
            progress: None,
            cancel: cancel.clone(),
        });
        let (progress_sender, progress_receiver) = smol::channel::unbounded::<Progress>();
        let task = cx.background_spawn(async move {
            let (context, session) = profile::exec_context(
                &profile,
                std::slice::from_ref(&url),
                &tokens,
                &signing_tools,
                askpass.as_ref(),
                true,
            )
            .map_err(|error| GitError::Invalid(error.to_string()))?;
            let mut on_progress = move |progress: Progress| {
                if progress_sender.try_send(progress).is_err() {
                    tracing::trace!("progress receiver closed");
                }
            };
            let destination = ryft_git::clone_repository(
                &git,
                &parent,
                &url,
                &name,
                &context,
                RunOptions {
                    stdin: None,
                    on_progress: Some(&mut on_progress),
                    cancel: Some(cancel),
                },
            )
            .inspect_err(|error| {
                signing::forget_rejected_passphrases(
                    error,
                    session.as_ref(),
                    &profile.id,
                    tokens.secrets(),
                )
            })?;
            let (pending_tokens, pending_passphrases) = session
                .map(|session| {
                    (
                        session.take_pending_tokens(),
                        session.take_pending_passphrases(),
                    )
                })
                .unwrap_or_default();
            Ok::<_, GitError>((destination, pending_tokens, pending_passphrases))
        });
        self._clone_task = cx.spawn_in(window, async move |this, cx| {
            while let Ok(progress) = progress_receiver.recv().await {
                let updated = this.update(cx, |this, cx| {
                    if let Some(cloning) = &mut this.cloning {
                        cloning.progress = Some(progress);
                        cx.notify();
                    }
                });
                if updated.is_err() {
                    return;
                }
            }
            let result = task.await;
            this.update_in(cx, |this, window, cx| {
                this.cloning = None;
                cx.notify();
                let (outcome, error_kind) = match &result {
                    Ok(_) => (TelemetryOutcome::Succeeded, None),
                    Err(error) if error.command_kind() == Some(CommandErrorKind::Cancelled) => {
                        (TelemetryOutcome::Cancelled, Some(error.telemetry_kind()))
                    }
                    Err(error) => (TelemetryOutcome::Failed, Some(error.telemetry_kind())),
                };
                crate::telemetry::record(
                    cx,
                    ryft_telemetry::Event::CloneFinished {
                        outcome,
                        error_kind: error_kind.map(ryft_telemetry::Name::new),
                        duration_ms: crate::telemetry::duration_ms(clone_started.elapsed()),
                        hosting,
                        from_github_list,
                    },
                );
                match result {
                    Ok((destination, pending_tokens, pending_passphrases)) => {
                        if !pending_tokens.is_empty() {
                            save_pending_tokens(pending_tokens, cx);
                        }
                        if !pending_passphrases.is_empty() {
                            save_pending_passphrases(pending_passphrases, cx);
                        }
                        this.open_path(destination, RepositorySource::Clone, window, cx);
                    }
                    Err(error) if error.command_kind() == Some(CommandErrorKind::Cancelled) => {}
                    Err(error) => {
                        let (summary, details) = match &error {
                            GitError::Command(command) => {
                                (command.to_string(), command.stderr.clone())
                            }
                            other => (other.to_string(), other.to_string()),
                        };
                        let kind = error.command_kind();
                        let error = OperationError {
                            kind,
                            summary,
                            details,
                            remote: None,
                            is_network: true,
                            github_sign_in: github_sign_in
                                .clone()
                                .filter(|_| kind == Some(CommandErrorKind::Authentication)),
                            object_format: None,
                        };
                        crate::telemetry::error_shown(ErrorArea::Clone, error_kind, cx);
                        push_failure("Clone failed".into(), &error, window, cx);
                    }
                }
            })
            .log_err();
        });
        cx.notify();
    }

    fn open_stash(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(repository) = self.repository().cloned() {
            dialogs::open_stash(repository, window, cx);
        }
    }

    fn pop_stash(&mut self, cx: &mut Context<Self>) {
        let has_stash = self.repository().is_some_and(|repository| {
            repository
                .read(cx)
                .snapshot()
                .is_some_and(|snapshot| !snapshot.stashes.is_empty())
        });
        if has_stash {
            self.run(Operation::StashPop(0), cx);
        }
    }

    fn stash_at(
        &mut self,
        index: usize,
        kind: crate::StashActionKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match kind {
            crate::StashActionKind::Apply => self.run(Operation::StashApply(index), cx),
            crate::StashActionKind::Pop => self.run(Operation::StashPop(index), cx),
            crate::StashActionKind::Drop => {
                if let Some(repository) = self.repository().cloned() {
                    dialogs::confirm_drop_stash(repository, index, window, cx);
                }
            }
        }
    }

    fn head_name(&self, cx: &App) -> SharedString {
        self.repository()
            .and_then(|repository| repository.read(cx).snapshot())
            .and_then(|snapshot| snapshot.head_branch().map(str::to_string))
            .unwrap_or_else(|| "HEAD".to_string())
            .into()
    }

    fn confirm_run(
        &self,
        confirmation: dialogs::Confirmation,
        operation: Operation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(repository) = self.repository().cloned() {
            dialogs::confirm_operation(repository, confirmation, operation, window, cx);
        }
    }

    fn merge_branch(&mut self, name: String, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(repository) = self.repository().cloned() {
            dialogs::open_merge(repository, name, window, cx);
        }
    }

    fn rebase_onto(&mut self, name: String, window: &mut Window, cx: &mut Context<Self>) {
        let head = self.head_name(cx);
        self.confirm_run(
            dialogs::Confirmation::new(format!("Rebase {head} onto {name}?"), "Rebase")
                .description("Your commits are replayed on top of the other branch."),
            Operation::Rebase { onto: name },
            window,
            cx,
        );
    }

    /// Shows the changes from HEAD to `oid`, or HEAD's own details when they
    /// are the same commit. With `since_fork`, shows instead what HEAD added
    /// since it forked from `oid`, even when that is nothing.
    fn compare_with_head(
        &mut self,
        oid: &str,
        since_fork: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(project) = self.active_project() else {
            return;
        };
        let repository = project.repository.clone();
        let focus = project.detail.read(cx).focus_handle().clone();
        let Some(head) = repository
            .read(cx)
            .snapshot()
            .and_then(|snapshot| snapshot.head_oid())
        else {
            window.push_notification(
                Notification::warning("There's no current commit to compare with."),
                cx,
            );
            return;
        };
        let Ok(oid) = ryft_git::parse_oid(oid) else {
            return;
        };
        let selection = if since_fork {
            Selection::Compare {
                base: oid,
                target: head,
                mode: CompareMode::MergeBase,
            }
        } else if oid == head {
            Selection::Commit(oid)
        } else {
            Selection::Compare {
                base: head,
                target: oid,
                mode: CompareMode::Direct,
            }
        };
        repository.update(cx, |repository, cx| repository.select(selection, cx));
        focus.focus(window, cx);
    }

    fn drop_branch(
        &mut self,
        action: &crate::DropBranch,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if action.source == action.target {
            return;
        }
        let Some(repository) = self.repository().cloned() else {
            return;
        };
        let head = repository
            .read(cx)
            .snapshot()
            .and_then(|snapshot| snapshot.head_branch().map(SharedString::from));
        dialogs::open_branch_drop(
            repository,
            action.source.clone(),
            action.source_remote,
            action.target.clone(),
            head,
            window,
            cx,
        );
    }

    fn commit_label(&self, oid: Oid, cx: &App) -> String {
        let summary = self
            .repository()
            .and_then(|repository| {
                repository
                    .read(cx)
                    .history()
                    .summary_of(oid)
                    .map(|commit| commit.summary.clone())
            })
            .unwrap_or_default();
        format!("{} {summary}", short_sha(oid))
            .trim_end()
            .to_string()
    }

    /// Cherry-picks or reverts `oid` after confirmation; merge commits use
    /// their first parent as the mainline.
    fn pick_or_revert(
        &mut self,
        oid: &str,
        revert: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(repository) = self.repository().cloned() else {
            return;
        };
        let oid = match ryft_git::parse_oid(oid) {
            Ok(oid) => oid,
            Err(error) => {
                window.push_notification(Notification::error(error.to_string()), cx);
                return;
            }
        };
        let label = self.commit_label(oid, cx);
        let head = self.head_name(cx);
        let workdir = repository.read(cx).workdir().to_path_buf();
        let parents = cx.background_spawn(async move { ryft_git::parent_count(&workdir, oid) });
        cx.spawn_in(window, async move |this, cx| {
            let parents = parents.await;
            this.update_in(cx, |this, window, cx| {
                let mainline = match parents {
                    Ok(count) => count > 1,
                    Err(error) => {
                        window.push_notification(Notification::error(error.to_string()), cx);
                        return;
                    }
                };
                let (confirmation, operation) = if revert {
                    (
                        dialogs::Confirmation::new(format!("Revert {label}?"), "Revert")
                            .description(format!("A new commit on {head} undoes its changes.")),
                        Operation::Revert { oid, mainline },
                    )
                } else {
                    (
                        dialogs::Confirmation::new(
                            format!("Cherry-pick {label} onto {head}?"),
                            "Cherry-pick",
                        ),
                        Operation::CherryPick {
                            oids: vec![oid],
                            mainline,
                        },
                    )
                };
                this.confirm_run(confirmation, operation, window, cx);
            })
            .log_err();
        })
        .detach();
    }

    fn interactive_rebase_from(&mut self, oid: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(repository) = self.repository().cloned() else {
            return;
        };
        let Ok(base) = ryft_git::parse_oid(oid) else {
            return;
        };
        let workdir = repository.read(cx).workdir().to_path_buf();
        let range = cx.background_spawn(async move { ryft_git::load_rebase_range(&workdir, base) });
        cx.spawn_in(window, async move |_, cx| {
            let range = range.await;
            cx.update(|window, cx| {
                let message = match range {
                    Ok(Some(commits)) if commits.iter().all(|commit| commit.parent_count <= 1) => {
                        rebase_editor::open_rebase_editor(repository, base, commits, window, cx);
                        return;
                    }
                    Ok(Some(_)) => {
                        "Interactive rebase across merge commits isn't supported".to_string()
                    }
                    Ok(None) => "Choose a commit of the current branch below HEAD.".to_string(),
                    Err(error) => error.to_string(),
                };
                window.push_notification(
                    Notification::warning(message).title("Interactive rebase"),
                    cx,
                );
            })
            .log_err();
        })
        .detach();
    }

    /// Lists the HEAD reflog of the shown worktree, read in the background,
    /// to create a branch at a commit HEAD was on.
    fn show_reflog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(repository) = self.repository().cloned() else {
            return;
        };
        let workdir = repository.read(cx).workdir().to_path_buf();
        let reflog = cx.background_spawn(async move { ryft_git::head_reflog(&workdir) });
        cx.spawn_in(window, async move |this, cx| {
            let reflog = reflog.await;
            this.update_in(cx, |this, window, cx| {
                // A list that arrives after the user moved to another tab
                // doesn't open over it.
                if this.repository() != Some(&repository) {
                    return;
                }
                match reflog {
                    Ok(entries) => dialogs::open_reflog(repository, entries, window, cx),
                    Err(error) => window.push_notification(
                        Notification::error(format!("Ryft couldn't read the reflog: {error}"))
                            .title("Recover from Reflog"),
                        cx,
                    ),
                }
            })
            .log_err();
        })
        .detach();
    }

    /// Rewords, squashes, fixes up or drops `oid` with an interactive rebase
    /// of the commits after it.
    fn edit_commit(
        &mut self,
        oid: &str,
        edit: crate::CommitEdit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::CommitEdit;

        let Some(repository) = self.repository().cloned() else {
            return;
        };
        let Ok(target) = ryft_git::parse_oid(oid) else {
            return;
        };
        let workdir = repository.read(cx).workdir().to_path_buf();
        let fold_into_parent = matches!(edit, CommitEdit::Squash | CommitEdit::Fixup);
        let range = cx.background_spawn(async move {
            ryft_git::load_edit_range(&workdir, target, fold_into_parent)
        });
        cx.spawn_in(window, async move |this, cx| {
            let range = range.await;
            this.update_in(cx, |this, window, cx| {
                let title = match edit {
                    CommitEdit::Reword => "Reword Commit",
                    CommitEdit::Squash => "Squash Commit",
                    CommitEdit::Fixup => "Fixup Commit",
                    CommitEdit::Drop => "Drop Commit",
                };
                let range = match range {
                    Ok(Ok(range)) => range,
                    Ok(Err(refusal)) => {
                        window.push_notification(
                            Notification::warning(refusal.message()).title(title),
                            cx,
                        );
                        return;
                    }
                    Err(error) => {
                        window.push_notification(
                            Notification::warning(error.to_string()).title(title),
                            cx,
                        );
                        return;
                    }
                };
                let published = repository
                    .read(cx)
                    .snapshot()
                    .is_some_and(|snapshot| snapshot.head_is_published);
                if edit == CommitEdit::Reword {
                    rebase_editor::open_reword_dialog(
                        repository, range, target, published, window, cx,
                    );
                    return;
                }
                let Some(program) = AppServices::global(cx).helper_program.clone() else {
                    window.push_notification(
                        Notification::error(
                            "Ryft can't find its own executable to run the rebase.",
                        )
                        .title(title),
                        cx,
                    );
                    return;
                };
                let label = this.commit_label(target, cx);
                let parent_label = range
                    .commits
                    .first()
                    .map(|parent| this.commit_label(parent.oid, cx))
                    .unwrap_or_default();
                let (confirmation, action, description) = match edit {
                    CommitEdit::Squash => (
                        dialogs::Confirmation::new(
                            format!("Squash {label} into {parent_label}?"),
                            "Squash",
                        ),
                        ryft_git::RebaseAction::Squash,
                        "The two commits become one with both messages.",
                    ),
                    CommitEdit::Fixup => (
                        dialogs::Confirmation::new(
                            format!("Fold {label} into {parent_label}?"),
                            "Fixup",
                        ),
                        ryft_git::RebaseAction::Fixup,
                        "The two commits become one with the parent's message.",
                    ),
                    CommitEdit::Drop | CommitEdit::Reword => (
                        dialogs::Confirmation::new(format!("Drop {label}?"), "Drop").danger(),
                        ryft_git::RebaseAction::Drop,
                        "Its changes are removed from the branch.",
                    ),
                };
                let mut description = description.to_string();
                if published {
                    description.push_str(
                        " These commits were already pushed, so the branch will need a force push.",
                    );
                }
                let operation = Operation::InteractiveRebase {
                    base: range.base,
                    head: rebase_editor::range_head(&range),
                    entries: ryft_git::edit_entries(&range, target, action, None),
                    helpers: crate::git_helpers::helper_commands(&program),
                };
                dialogs::confirm_operation(
                    repository,
                    confirmation.description(description),
                    operation,
                    window,
                    cx,
                );
            })
            .log_err();
        })
        .detach();
    }

    /// Cherry-picks, squashes or reorders the commits `oids`, newest first.
    fn edit_commits(
        &mut self,
        oids: &[SharedString],
        edit: crate::CommitsEdit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::CommitsEdit;

        let Some(repository) = self.repository().cloned() else {
            return;
        };
        let Ok(mut targets) = oids
            .iter()
            .map(|oid| ryft_git::parse_oid(oid))
            .collect::<Result<Vec<_>, _>>()
        else {
            return;
        };
        // Git applies commits oldest first.
        targets.reverse();
        if edit == CommitsEdit::CherryPick && targets.len() == 1 {
            self.pick_or_revert(&oids[0], false, window, cx);
            return;
        }
        let title = match edit {
            CommitsEdit::CherryPick => "Cherry-pick Commits",
            CommitsEdit::Squash => "Squash Commits",
            CommitsEdit::Reorder if targets.len() == 1 => "Reorder Commit",
            CommitsEdit::Reorder => "Reorder Commits",
        };
        // Squash and Reorder rebase through Ryft's own editors; a cherry-pick
        // needs no editor.
        let program = AppServices::global(cx).helper_program.clone();
        if edit != CommitsEdit::CherryPick && program.is_none() {
            window.push_notification(
                Notification::error("Ryft can't find its own executable to run the rebase.")
                    .title(title),
                cx,
            );
            return;
        }
        let head = self.head_name(cx);
        let workdir = repository.read(cx).workdir().to_path_buf();
        let range_targets = targets.clone();
        let refusal_head = head.clone();
        // A refusal, or the range Squash and Reorder rewrite.
        let range = cx.background_spawn(async move {
            let range = match edit {
                CommitsEdit::CherryPick => {
                    for oid in &range_targets {
                        if ryft_git::parent_count(&workdir, *oid)? > 1 {
                            return Ok(Err(
                                "Cherry-picking several commits that include a merge isn't supported."
                                    .to_string(),
                            ));
                        }
                    }
                    // Git would stop on each of them as an empty commit.
                    let contained = ryft_git::commits_in_head(&workdir, &range_targets)?;
                    if !contained.is_empty() {
                        let what = if contained.len() == 1 {
                            "One of these commits is".to_string()
                        } else {
                            format!("{} of these commits are", contained.len())
                        };
                        return Ok(Err(format!(
                            "{what} already on {refusal_head}. Select only commits it doesn't have."
                        )));
                    }
                    return Ok(Ok(None));
                }
                CommitsEdit::Squash => ryft_git::load_commits_range(&workdir, &range_targets, 0)?,
                CommitsEdit::Reorder => {
                    ryft_git::load_commits_range(&workdir, &range_targets, REORDER_OLDER_COMMITS)?
                }
            };
            Ok::<_, GitError>(
                range
                    .map(Some)
                    .map_err(|refusal| refusal.message().to_string()),
            )
        });
        cx.spawn_in(window, async move |this, cx| {
            let range = range.await;
            this.update_in(cx, |this, window, cx| {
                let range = match range {
                    Ok(Ok(range)) => range,
                    Ok(Err(message)) => {
                        window.push_notification(Notification::warning(message).title(title), cx);
                        return;
                    }
                    Err(error) => {
                        window.push_notification(
                            Notification::warning(error.to_string()).title(title),
                            cx,
                        );
                        return;
                    }
                };
                let count = targets.len();
                let published = repository
                    .read(cx)
                    .snapshot()
                    .is_some_and(|snapshot| snapshot.head_is_published);
                match (edit, range, program) {
                    (CommitsEdit::Reorder, Some(range), _) => {
                        rebase_editor::open_reorder_dialog(
                            repository, range, targets, published, window, cx,
                        );
                    }
                    (CommitsEdit::Squash, Some(range), Some(program)) => {
                        let oldest = this.commit_label(targets[0], cx);
                        let mut description = format!(
                            "The {count} commits become one with all their messages, in place of {oldest}."
                        );
                        let moved = squash_moved_commits(&range, &targets);
                        if moved == 1 {
                            description.push_str(
                                " The commit between them that isn't selected moves after it.",
                            );
                        } else if moved > 1 {
                            description.push_str(&format!(
                                " The {moved} commits between them that aren't selected move after it."
                            ));
                        }
                        if published {
                            description.push_str(
                                " These commits were already pushed, so the branch will need a force push.",
                            );
                        }
                        let operation = Operation::InteractiveRebase {
                            base: range.base,
                            head: rebase_editor::range_head(&range),
                            entries: ryft_git::squash_entries(&range, &targets),
                            helpers: crate::git_helpers::helper_commands(&program),
                        };
                        dialogs::confirm_operation(
                            repository,
                            dialogs::Confirmation::new(
                                format!("Squash {count} commits into one?"),
                                "Squash",
                            )
                            .description(description),
                            operation,
                            window,
                            cx,
                        );
                    }
                    _ => {
                        this.confirm_run(
                            dialogs::Confirmation::new(
                                format!("Cherry-pick {count} commits onto {head}?"),
                                "Cherry-pick",
                            )
                            .description("They are applied oldest first."),
                            Operation::CherryPick {
                                oids: targets,
                                mainline: false,
                            },
                            window,
                            cx,
                        );
                    }
                }
            })
            .log_err();
        })
        .detach();
    }

    fn prompt_init(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Create Repository".into()),
        });
        let services = AppServices::global(cx);
        let git = services.git.clone();
        let default_branch = services.settings.default_branch_name.clone();
        let format = match services.settings.new_repository_hash {
            ryft_config::HashAlgorithm::Sha1 => ryft_git::ObjectFormat::Sha1,
            ryft_config::HashAlgorithm::Sha256 => ryft_git::ObjectFormat::Sha256,
        };
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = paths.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let result = match git {
                Some(git) => {
                    cx.background_executor()
                        .spawn(async move {
                            let created = !path.join(".git").exists();
                            if created {
                                ryft_git::init_repository(&git, &path, &default_branch, format)?;
                            }
                            Ok::<_, GitError>((path, created))
                        })
                        .await
                }
                None => Err(GitError::Invalid("Git isn't available yet.".to_string())),
            };
            this.update_in(cx, |this, window, cx| match result {
                Ok((path, created)) => {
                    if created {
                        crate::telemetry::record(
                            cx,
                            ryft_telemetry::Event::RepositoryInitialized {},
                        );
                    }
                    this.open_path(path, RepositorySource::Init, window, cx)
                }
                Err(error) => window.push_notification(
                    Notification::error(error.to_string()).title("Couldn't create repository"),
                    cx,
                ),
            })
            .log_err();
        })
        .detach();
    }

    /// Switches to the local branch of the same name when one exists;
    /// otherwise creates a tracking branch.
    fn checkout_remote(&self, remote: String, branch: String, cx: &mut Context<Self>) {
        let has_local = self.repository().is_some_and(|repository| {
            repository
                .read(cx)
                .snapshot()
                .is_some_and(|snapshot| snapshot.local_branch(&branch).is_some())
        });
        let target = if has_local {
            SwitchTarget::Local(branch)
        } else {
            SwitchTarget::Remote { remote, branch }
        };
        self.run(Operation::Switch(target), cx);
    }

    fn open_new_branch(
        &mut self,
        start: Option<BranchStart>,
        initial_name: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(repository) = self.repository().cloned() else {
            return;
        };
        let start = start.or_else(|| self.selected_commit_start(cx));
        dialogs::open_new_branch(repository, start, initial_name, true, window, cx);
    }

    fn selected_commit_start(&self, cx: &App) -> Option<BranchStart> {
        let Some(Selection::Commit(oid)) = self.repository()?.read(cx).selection() else {
            return None;
        };
        Some(BranchStart {
            reference: oid.to_string(),
            label: self.commit_label(oid, cx).into(),
        })
    }

    /// The remote tags and similar refs go to: HEAD's upstream remote, else
    /// `origin`, else the only or first remote.
    fn default_remote(&self, cx: &App) -> Option<String> {
        let snapshot = self.repository()?.read(cx).snapshot()?;
        snapshot
            .head_upstream()
            .map(|upstream| upstream.remote.clone())
            .or_else(|| {
                snapshot
                    .remotes
                    .iter()
                    .find(|remote| remote.name == "origin")
                    .or_else(|| snapshot.remotes.first())
                    .map(|remote| remote.name.clone())
            })
    }

    fn create_tag_at(&mut self, oid: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(repository) = self.repository().cloned() else {
            return;
        };
        let start = match ryft_git::parse_oid(oid) {
            Ok(oid) => Some(BranchStart {
                reference: oid.to_string(),
                label: self.commit_label(oid, cx).into(),
            }),
            Err(_) => self.selected_commit_start(cx),
        }
        .unwrap_or(BranchStart {
            reference: "HEAD".to_string(),
            label: "HEAD".into(),
        });
        let remote = self.default_remote(cx);
        dialogs::open_create_tag(repository, start, remote, window, cx);
    }

    fn reset_to(
        &mut self,
        oid: &str,
        mode: ResetMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Ok(oid) = ryft_git::parse_oid(oid) else {
            return;
        };
        let head = self.head_name(cx);
        let expected = self
            .repository()
            .and_then(|repository| repository.read(cx).snapshot()?.head_oid());
        let label = self.commit_label(oid, cx);
        let (description, confirmation) = match mode {
            ResetMode::Soft => (
                "Commits after it are undone; their changes stay staged.",
                dialogs::Confirmation::new(format!("Soft reset {head} to {label}?"), "Reset"),
            ),
            ResetMode::Mixed => (
                "Commits after it are undone; their changes stay in the working tree, unstaged.",
                dialogs::Confirmation::new(format!("Mixed reset {head} to {label}?"), "Reset"),
            ),
            ResetMode::Hard => (
                "Commits after it and all uncommitted changes are discarded. Repository → Undo brings them back.",
                dialogs::Confirmation::new(format!("Hard reset {head} to {label}?"), "Reset")
                    .danger(),
            ),
        };
        self.confirm_run(
            confirmation.description(description),
            Operation::Reset {
                target: oid.to_string(),
                mode,
                expected,
            },
            window,
            cx,
        );
    }

    fn undo_last_commit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(repository) = self.repository() else {
            return;
        };
        let repository = repository.read(cx);
        let Some(snapshot) = repository.snapshot().cloned() else {
            return;
        };
        let Some(head) = snapshot.head_oid() else {
            window.push_notification(Notification::warning("There's no commit to undo."), cx);
            return;
        };
        let history = repository.history();
        let has_parent = history.topology.as_ref().is_some_and(|topology| {
            topology
                .row_by_oid
                .get(&head)
                .and_then(|row| topology.parents.get(*row as usize))
                .is_some_and(|parents| !parents.is_empty())
        });
        if !has_parent {
            window.push_notification(
                Notification::warning("The first commit of a branch can't be undone."),
                cx,
            );
            return;
        }
        let label = self.commit_label(head, cx);
        let mut description =
            "The commit is removed from the branch; its changes stay staged.".to_string();
        if snapshot.head_is_published {
            description
                .push_str(" It is already pushed, so publishing the result needs a force push.");
        }
        self.confirm_run(
            dialogs::Confirmation::new(format!("Undo commit {label}?"), "Undo Commit")
                .description(description),
            Operation::Reset {
                target: "HEAD~1".to_string(),
                mode: ResetMode::Soft,
                expected: Some(head),
            },
            window,
            cx,
        );
    }

    /// Undoes or redoes the newest Git operation, after confirmation when it
    /// moves a branch whose commits are already pushed.
    fn undo_or_redo(&mut self, redo: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(repository) = self.repository().cloned() else {
            return;
        };
        let state = repository.read(cx);
        let published = state
            .snapshot()
            .is_some_and(|snapshot| snapshot.head_is_published);
        let entry = if redo {
            state.redo_entry()
        } else {
            state.undo_entry()
        };
        let verb = if redo { "Redo" } else { "Undo" };
        let title = entry
            .filter(|entry| entry.moves_head() && published)
            .map(|entry| format!("{verb} {}?", entry.label()));
        let step = move |repository: &mut Repository, cx: &mut Context<Repository>| {
            if redo {
                repository.redo(cx)
            } else {
                repository.undo(cx)
            }
        };
        match title {
            Some(title) => dialogs::confirm(
                dialogs::Confirmation::new(title, verb).description(
                    "These commits are already pushed. Publishing the result needs a force push.",
                ),
                move |_, cx| repository.update(cx, step),
                window,
                cx,
            ),
            None => repository.update(cx, step),
        }
    }

    fn push_tag(&mut self, name: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(remote) = self.default_remote(cx) else {
            window.push_notification(
                Notification::warning("No remote configured. Add one in Repository Settings."),
                cx,
            );
            return;
        };
        self.run(Operation::PushTag { remote, name }, cx);
    }

    fn delete_tag(
        &mut self,
        name: String,
        remote: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !remote {
            self.confirm_run(
                dialogs::Confirmation::new(format!("Delete tag {name}?"), "Delete").danger(),
                Operation::DeleteTag { name },
                window,
                cx,
            );
            return;
        }
        let Some(remote) = self.default_remote(cx) else {
            return;
        };
        self.confirm_run(
            dialogs::Confirmation::new(format!("Delete tag {name} from {remote}?"), "Delete")
                .danger(),
            Operation::DeleteRemoteTag { remote, name },
            window,
            cx,
        );
    }

    fn render_branch_button(
        &self,
        project: &OpenProject,
        name_max_width: Pixels,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let snapshot = project.repository.read(cx).snapshot().cloned();
        let (label, detached): (SharedString, bool) =
            match snapshot.as_ref().map(|snapshot| &snapshot.head) {
                Some(HeadState::Branch { name, .. }) | Some(HeadState::Unborn { name }) => {
                    (name.clone().into(), false)
                }
                Some(HeadState::Detached { oid }) => {
                    (format!("Detached at {}", short_sha(*oid)).into(), true)
                }
                None => ("…".into(), false),
            };
        let picker = project.branch_picker.clone();
        let focus_picker = picker.clone();
        Popover::new("branch-switcher")
            .anchor(gpui_kit::Anchor::TopLeft)
            .trigger(
                Button::new("branch-button")
                    .ghost()
                    .small()
                    .icon(gpui_kit::assets::IconName::GitBranch)
                    .child(div().max_w(name_max_width).truncate().child(label))
                    .dropdown_caret(true)
                    .when(detached, |button| button.text_color(cx.theme().warning)),
            )
            .on_open_change(move |open, window, cx| {
                if *open {
                    focus_picker.update(cx, |picker, cx| picker.focus(window, cx));
                }
            })
            .content(move |_, _, cx| {
                let popover = cx.entity().downgrade();
                picker.update(cx, |picker, _| {
                    picker.delegate_mut().popover = Some(popover)
                });
                List::new(&picker).w(px(320.)).max_h(px(420.))
            })
            .into_any_element()
    }

    fn render_repository_switcher(
        &self,
        title: SharedString,
        name_max_width: Pixels,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let switcher = self.repository_switcher.clone();
        let open_switcher = switcher.clone();
        let current = self
            .repository()
            .map(|repository| repository.read(cx).location().workdir.clone());
        Popover::new("repository-switcher")
            .anchor(gpui_kit::Anchor::TopLeft)
            .trigger(
                Button::new("repository-button")
                    .ghost()
                    .small()
                    .icon(gpui_kit::assets::IconName::FolderGit2)
                    .child(
                        div()
                            .max_w(name_max_width)
                            .truncate()
                            .font_semibold()
                            .child(title),
                    )
                    .dropdown_caret(true)
                    .tooltip_with_action(
                        "Switch repository",
                        &crate::SwitchRepository,
                        Some("Workspace"),
                    ),
            )
            .on_open_change(move |open, window, cx| {
                if *open {
                    crate::telemetry::view_opened(View::RepositorySwitcher, cx);
                    let services = AppServices::global(cx);
                    let recents = services
                        .state
                        .recent_for(&services.active_profile().id)
                        .to_vec();
                    open_switcher.update(cx, |switcher, cx| {
                        switcher
                            .delegate_mut()
                            .set_recents(&recents, current.as_deref());
                        cx.notify();
                        switcher.focus(window, cx);
                    });
                }
            })
            .content(move |_, _, cx| {
                let popover = cx.entity().downgrade();
                switcher.update(cx, |switcher, _| {
                    switcher.delegate_mut().popover = Some(popover)
                });
                List::new(&switcher).w(px(420.)).max_h(px(460.))
            })
    }

    pub fn choose_repository(
        &mut self,
        choice: RepositoryChoice,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match choice {
            RepositoryChoice::Recent { path, current, .. } => {
                if !current {
                    self.open_path(path, RepositorySource::Switcher, window, cx);
                }
            }
            RepositoryChoice::Open => self.prompt_open(window, cx),
            RepositoryChoice::Clone => dialogs::open_clone(cx.entity().downgrade(), window, cx),
            RepositoryChoice::Init => self.prompt_init(window, cx),
        }
    }

    fn focus_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(project) = self.active_project() {
            let input = project.graph.read(cx).search_input().clone();
            input.update(cx, |input, cx| input.focus(window, cx));
        }
    }

    /// One tab per open repository; nothing while no repository is open.
    /// New tabs open with ⌘T or File → New Tab.
    fn render_tabs(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        use gpui_kit::{
            assets::IconName,
            component::tab::{Tab, TabBar},
        };

        if self.projects.is_empty() {
            return None;
        }
        let workspace = cx.entity().downgrade();
        let tabs: Vec<Tab> = self
            .projects
            .iter()
            .enumerate()
            .map(|(ix, project)| {
                let repository = project.repository.read(cx);
                let path: SharedString = repository.workdir().display().to_string().into();
                let tooltip = path.clone();
                let close_workspace = workspace.clone();
                let activate_workspace = workspace.clone();
                // Tabs share the bar's width equally, like browser tabs, and
                // scroll once they reach their minimum width.
                Tab::new()
                    .flex_1()
                    .min_w(px(TAB_MIN_WIDTH))
                    .child(
                        // Like browser tabs they switch on press rather than on
                        // release. The tab itself stops mouse-down propagation,
                        // so the press is caught by its content, which fills it.
                        div()
                            .id(keyed_id("tab", path.clone()))
                            .flex_1()
                            .h_full()
                            .flex()
                            .items_center()
                            .justify_center()
                            .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                                activate_workspace
                                    .update(cx, |workspace, cx| {
                                        workspace.activate_tab(ix, window, cx)
                                    })
                                    .log_err();
                            })
                            .tooltip(move |window, cx| {
                                Tooltip::new(tooltip.clone()).build(window, cx)
                            })
                            .child(repository.name())
                            .test_support(),
                    )
                    .suffix(
                        Button::new(keyed_id("tab-close", path))
                            .ghost()
                            .xsmall()
                            .icon(IconName::X)
                            .tooltip("Close Tab")
                            .on_click(move |_, window, cx| {
                                cx.stop_propagation();
                                close_workspace
                                    .update(cx, |workspace, cx| workspace.close_tab(ix, window, cx))
                                    .log_err();
                            }),
                    )
            })
            .collect();
        let bar = TabBar::new("repository-tabs")
            .children(tabs)
            .when_some(self.active, |bar, ix| bar.selected_index(ix))
            // A click on the tab's edge, outside its content, switches on release.
            .on_click(move |ix, window, cx| {
                workspace
                    .update(cx, |workspace, cx| {
                        if workspace.active != Some(*ix) {
                            workspace.activate_tab(*ix, window, cx);
                        }
                    })
                    .log_err();
            });
        Some(bar.into_any_element())
    }

    fn render_status_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let operation = self.render_operation(cx);
        let services = AppServices::global(cx);
        let profile = services.active_profile();
        let profile_avatar = github::profile_avatar(profile, px(12.), cx);
        let identity: SharedString = if profile.has_identity() {
            format!("{} <{}>", profile.author_name, profile.author_email).into()
        } else {
            "No identity set".into()
        };
        let git_error = services.git_error.clone();
        let repository = self.repository().map(|repository| repository.read(cx));
        let workdir = repository.map(|repository| repository.location().workdir.clone());
        let snapshot = repository.and_then(|repository| repository.snapshot().cloned());
        let mismatch = snapshot
            .as_ref()
            .is_some_and(|snapshot| profile::identity_mismatch(snapshot, profile));
        let sequence: Option<SharedString> = snapshot.as_ref().and_then(|snapshot| match &snapshot
            .state
        {
            SequenceState::Clean => None,
            SequenceState::Merge => Some("MERGING".into()),
            SequenceState::Rebase => Some("REBASING".into()),
            SequenceState::CherryPick => Some("CHERRY-PICKING".into()),
            SequenceState::Revert => Some("REVERTING".into()),
            SequenceState::Other(state) => Some(state.to_uppercase().into()),
        });
        StatusBar::new()
            .left(
                h_flex()
                    .gap_2()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .when_some(workdir, |this, workdir| {
                        this.child(
                            div()
                                .id("status-workdir")
                                .cursor_pointer()
                                .child(workdir_label(&workdir))
                                .on_click(move |_, _, cx| cx.reveal_path(&workdir)),
                        )
                    })
                    .when_some(sequence, |this, sequence| {
                        this.child(
                            div()
                                .id("status-sequence")
                                .px_1p5()
                                .rounded(cx.theme().radius)
                                .bg(cx.theme().warning.opacity(0.15))
                                .text_color(cx.theme().warning)
                                .font_semibold()
                                .child(sequence),
                        )
                    })
                    .when_some(git_error, |this, error| {
                        this.child(div().text_color(cx.theme().danger).child(error))
                    }),
            )
            .left(operation)
            .right(
                h_flex()
                    .gap_2()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .when(mismatch, |this| {
                        this.child(
                            div()
                                .id("status-identity-warning")
                                .child(
                                    Icon::new(gpui_kit::assets::IconName::TriangleAlert)
                                        .xsmall()
                                        .text_color(cx.theme().warning),
                                )
                                .tooltip(|window, cx| {
                                    Tooltip::new(
                                        "This repository commits under a different identity outside Ryft",
                                    )
                                    .build(window, cx)
                                }),
                        )
                    })
                    .child(profile_avatar)
                    .child(identity),
            )
    }

    fn render_operation(&self, cx: &mut Context<Self>) -> AnyElement {
        let repository = self.repository().map(|repository| repository.read(cx));
        let operation = match &self.cloning {
            Some(cloning) => Some((
                cloning.label.clone(),
                cloning.progress.clone(),
                true,
                cloning.cancel.clone(),
            )),
            None => repository.and_then(|repository| {
                repository.operation().map(|operation| {
                    (
                        operation.label.clone(),
                        operation.progress.clone(),
                        operation.is_network,
                        operation.cancel.clone(),
                    )
                })
            }),
        };
        let background_error =
            repository.and_then(|repository| repository.background_error().cloned());
        h_flex()
            .gap_2()
            .text_xs()
            .text_color(cx.theme().muted_foreground)
            .when_some(operation, |this, (label, progress, is_network, cancel)| {
                let phase = progress
                    .as_ref()
                    .map(|progress| progress.phase.clone())
                    .filter(|phase| !phase.is_empty());
                let percent = progress.as_ref().and_then(|progress| progress.percent);
                this.child(Spinner::new().xsmall())
                    .child(label)
                    .when_some(phase, |this, phase| {
                        this.child(div().truncate().child(phase))
                    })
                    .child(
                        ProgressBar::new("operation-progress")
                            .w(px(80.))
                            .when_some(percent, |bar, percent| bar.value(f32::from(percent)))
                            .when(percent.is_none(), |bar| bar.loading(true)),
                    )
                    .when(is_network, |this| {
                        this.child(
                            Button::new("operation-cancel")
                                .ghost()
                                .xsmall()
                                .label("Cancel")
                                .on_click(move |_, _, _| cancel.store(true, Ordering::Relaxed)),
                        )
                    })
            })
            .when_some(background_error, |this, error| {
                this.child(div().text_color(cx.theme().warning).child(error))
            })
            .into_any_element()
    }

    fn render_welcome(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let services = AppServices::global(cx);
        let profile = services.active_profile().clone();
        let recents = services.state.recent_for(&profile.id).to_vec();
        let signed_in = profile.github.is_some();
        let greeting: SharedString = match profile.author_name.split_whitespace().next() {
            Some(name) => format!("Good to see you, {name}").into(),
            None => "Welcome to Ryft".into(),
        };
        let theme = cx.theme();
        let (muted, border, radius, hover) = (
            theme.muted_foreground,
            theme.border,
            theme.radius_lg,
            theme.list_hover,
        );
        let tile = |id: &'static str,
                    icon: gpui_kit::assets::IconName,
                    color: u8,
                    title: &'static str,
                    description: &'static str,
                    action: Box<dyn gpui_kit::Action>| {
            let key = Kbd::binding_for_action(action.as_ref(), Some("Workspace"), window);
            ui::action_tile(
                id,
                (icon, color),
                title,
                description.into(),
                key,
                move |_, window, cx| window.dispatch_action(action.boxed_clone(), cx),
                cx,
            )
        };
        let tiles = h_flex()
            .gap_3()
            .items_stretch()
            .child(tile(
                "welcome-open",
                gpui_kit::assets::IconName::FolderOpen,
                4,
                "Open",
                "A folder that's already a Git repository",
                Box::new(OpenRepository),
            ))
            .child(tile(
                "welcome-clone",
                gpui_kit::assets::IconName::CloudDownload,
                1,
                "Clone",
                "From GitHub or any URL",
                Box::new(CloneRepository),
            ))
            .child(tile(
                "welcome-init",
                gpui_kit::assets::IconName::FolderPlus,
                0,
                "New",
                "Start a fresh repository",
                Box::new(InitRepository),
            ));
        let content = v_flex()
            .w(px(760.))
            .gap_8()
            .child(
                h_flex()
                    .gap_4()
                    .child(if self.cloning.is_some() {
                        brand::loading_mark("welcome-cloning-mark", px(72.)).into_any_element()
                    } else {
                        brand::animated_mark("welcome-mark", px(72.)).into_any_element()
                    })
                    .child(
                        v_flex()
                            .items_start()
                            .gap_1p5()
                            .child(div().text_2xl().font_semibold().child(greeting))
                            .child(profile_chip(&profile, cx)),
                    ),
            )
            .child(tiles)
            .when(!signed_in, |this| {
                this.child(
                    h_flex()
                        .id("welcome-github")
                        .gap_3()
                        .p_4()
                        .rounded(radius)
                        .border_1()
                        .border_color(border)
                        .cursor_pointer()
                        .hover(move |style| style.bg(hover))
                        .child(ui::icon_tile(
                            gpui_kit::assets::IconName::Github,
                            4,
                            px(32.),
                            cx,
                        ))
                        .child(div().flex_1().text_sm().child(
                            "Connect GitHub to see pull requests, Actions and your repositories",
                        ))
                        .child(
                            div()
                                .px_3()
                                .py_1()
                                .rounded(cx.theme().radius)
                                .border_1()
                                .border_color(border)
                                .text_sm()
                                .font_medium()
                                .child("Sign In…"),
                        )
                        .on_click(|_, window, cx| {
                            window.dispatch_action(Box::new(crate::SignInToGitHub), cx)
                        })
                        .test_support(),
                )
            })
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        div()
                            .pb_1()
                            .text_xs()
                            .font_semibold()
                            .text_color(muted)
                            .child("RECENT REPOSITORIES"),
                    )
                    .when(recents.is_empty(), |this| {
                        this.child(
                            div()
                                .py_2()
                                .text_sm()
                                .text_color(muted)
                                .child("No recent repositories"),
                        )
                    })
                    .children(recents.into_iter().map(|recent| {
                        let exists = recent.path.exists();
                        let name = recent
                            .path
                            .file_name()
                            .map(|name| name.to_string_lossy().into_owned())
                            .unwrap_or_else(|| recent.path.display().to_string());
                        let key = recent.path.display().to_string();
                        let open_path = recent.path.clone();
                        let remove_path = recent.path.clone();
                        ListItem::new(keyed_id("recent-repository", key.clone()))
                            .disabled(!exists)
                            .child(
                                h_flex()
                                    .w_full()
                                    .gap_3()
                                    .py_0p5()
                                    .when(!exists, |this| this.text_color(muted))
                                    .child(Avatar::new().name(name.clone()).small())
                                    .child(
                                        v_flex()
                                            .flex_1()
                                            .min_w_0()
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_semibold()
                                                    .truncate()
                                                    .child(name),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(muted)
                                                    .truncate()
                                                    .child(workdir_label(&recent.path)),
                                            ),
                                    )
                                    .when(!exists, |this| {
                                        this.child(
                                            Button::new(keyed_id("remove-recent", key))
                                                .ghost()
                                                .xsmall()
                                                .label("Remove")
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.remove_recent(remove_path.clone(), cx)
                                                })),
                                        )
                                    })
                                    .child(
                                        div()
                                            .flex_none()
                                            .text_xs()
                                            .text_color(muted)
                                            .child(relative_date(recent.last_opened)),
                                    ),
                            )
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if exists {
                                    this.open_path(
                                        open_path.clone(),
                                        RepositorySource::Recent,
                                        window,
                                        cx,
                                    );
                                }
                            }))
                    })),
            );
        div().id("welcome").size_full().overflow_y_scroll().child(
            v_flex()
                .min_h_full()
                .items_center()
                .justify_center()
                .py_10()
                .child(content),
        )
    }

    fn render_project(&self, project: &OpenProject, cx: &mut Context<Self>) -> impl IntoElement {
        let state = &AppServices::global(cx).state;
        let sidebar_width = state.sidebar_width.unwrap_or(DEFAULT_SIDEBAR_WIDTH);
        let detail_width = state.detail_width.unwrap_or(DEFAULT_DETAIL_WIDTH);
        h_resizable("workspace-panes")
            .with_state(&self.split)
            .child(
                resizable_panel()
                    .visible(self.sidebar_visible)
                    .size(px(sidebar_width))
                    .size_range(px(160.)..px(440.))
                    .child(project.sidebar.clone()),
            )
            .child(resizable_panel().size_range(px(320.)..px(10_000.)).child(
                if project.github.read(cx).log().is_some() {
                    project.log_view.clone().into_any_element()
                } else if let Some(open) = project.repository.read(cx).open_file() {
                    if open.source == FileSource::Conflict {
                        project.conflict.clone().into_any_element()
                    } else {
                        project.diff.clone().into_any_element()
                    }
                } else if project.repository.read(cx).inspection().is_some() {
                    project.file_view.clone().into_any_element()
                } else {
                    project.graph.clone().into_any_element()
                },
            ))
            .child(
                resizable_panel()
                    .size(px(detail_width))
                    .size_range(px(240.)..px(640.))
                    .child(project.detail.clone()),
            )
    }
}

/// The remote branch a branch without an upstream pulls from: the branch of
/// the same name on the remote that has one, preferring `origin`, or else on
/// `origin` or the only remote, which `git pull` asks for that branch.
fn pull_source(snapshot: &ryft_git::RepoSnapshot, name: &str) -> Option<(String, String)> {
    let known = snapshot
        .remote_branches
        .iter()
        .filter(|branch| branch.name == name)
        .map(|branch| branch.remote.as_str());
    let remotes = snapshot.remotes.iter().map(|remote| remote.name.as_str());
    let pick = |names: Vec<&str>| match names.as_slice() {
        [only] => Some(only.to_string()),
        names => names.contains(&"origin").then(|| "origin".to_string()),
    };
    let remote = pick(known.collect()).or_else(|| pick(remotes.collect()))?;
    Some((remote, name.to_string()))
}

/// What converting the repository changes, for its confirmation.
fn conversion_description(check: &ryft_git::ConversionCheck) -> String {
    let target = ryft_git::object_format_name(check.target);
    let mut text = format!(
        "Every commit gets a new {target} ID. Branches, tags, stashes and your uncommitted changes stay. Commit signatures are removed, the undo history and reflog are cleared, and remote branches return with the next fetch. The old repository is kept in .git as a backup."
    );
    if check.has_notes {
        text.push_str(" Git notes aren't converted.");
    }
    text
}

/// The actionable explanation shown for a failed git command.
pub fn failure_message(error: &OperationError, profile_name: &str) -> String {
    let remote = error.remote.as_deref().unwrap_or("the remote");
    match error.kind {
        Some(CommandErrorKind::Authentication) => match &error.github_sign_in {
            Some(GitHubSignIn::SignedIn(login)) => format!(
                "GitHub no longer accepts the sign-in of {login} for profile “{profile_name}”. Sign in to GitHub again to fetch and push."
            ),
            Some(GitHubSignIn::SignedOut) => format!(
                "Sign in to GitHub to fetch and push to {remote} with profile “{profile_name}”."
            ),
            None => format!(
                "Authentication failed for {remote}. Check the SSH key or HTTPS token of profile “{profile_name}” in Settings → Profiles, or add your key to the agent with ssh-add."
            ),
        },
        Some(CommandErrorKind::Network) => {
            format!("Couldn't reach {remote}. Check your connection.")
        }
        // A lease that no longer matches the remote; any other rejection,
        // such as a protected branch, keeps its usual explanation.
        Some(CommandErrorKind::Rejected) if lease_expired(error) => {
            "The remote branch changed. Fetch and review it before force-pushing again."
                .to_string()
        }
        Some(CommandErrorKind::Rejected) => {
            "Push rejected: the remote has commits you don't have. Pull first, then push."
                .to_string()
        }
        Some(CommandErrorKind::HashMismatch) => {
            let local = error.object_format.unwrap_or(ryft_git::ObjectFormat::Sha1);
            format!(
                "This repository uses {}, but {remote} uses {}. Git can't push or pull between them. Convert this repository to {} to work with {remote}.",
                ryft_git::object_format_name(local),
                ryft_git::object_format_name(ryft_git::other_object_format(local)),
                ryft_git::object_format_name(ryft_git::other_object_format(local)),
            )
        }
        Some(CommandErrorKind::UnrelatedHistories) => format!(
            "This branch and the one on {remote} share no commits, such as when {remote} was created with its own README. Combine Histories merges both, keeping every file."
        ),
        Some(CommandErrorKind::Diverged) => "Can't fast-forward: local and remote branches have diverged. Use Pull (merge) or Pull (rebase).".to_string(),
        Some(CommandErrorKind::WouldOverwrite) => {
            "Your local changes would be overwritten. Commit or stash them first.".to_string()
        }
        Some(CommandErrorKind::Locked) => "Another Git process is using this repository (index.lock exists). Retry when it finishes.".to_string(),
        Some(CommandErrorKind::NothingToCommit) => "Nothing to commit.".to_string(),
        Some(CommandErrorKind::Cancelled) => "Cancelled.".to_string(),
        Some(CommandErrorKind::Signing) => {
            let details = error.details.to_lowercase();
            let mentions = |needles: &[&str]| needles.iter().any(|needle| details.contains(needle));
            let hint = if mentions(&["'gpg.format'"]) {
                "Your Git configuration has a gpg.format Git doesn't accept. Remove it in Settings → Profiles → Commit signing."
            } else if mentions(&["inappropriate ioctl for device", "pinentry"]) {
                "GnuPG couldn't ask for your passphrase. Install a graphical pinentry (pinentry-mac on macOS, Gpg4win on Windows) and set it as pinentry-program in gpg-agent.conf."
            } else if mentions(&["incorrect passphrase", "bad passphrase"]) {
                "The passphrase was wrong; Ryft asks for it again next time."
            } else if mentions(&["no secret key", "no private key found", "no such file"]) {
                "The signing key wasn't found. Choose another key in Settings → Profiles."
            } else {
                "Check the signing key in Settings → Profiles, or use Test Signing there."
            };
            format!(
                "Couldn't sign with profile “{profile_name}”: {}. {hint}",
                error.summary.trim_end_matches('.')
            )
        }
        _ => error.summary.clone(),
    }
}

/// Whether Git refused a push with a lease because the remote branch is no
/// longer where the lease expected it.
fn lease_expired(error: &OperationError) -> bool {
    error.kind == Some(CommandErrorKind::Rejected) && error.details.contains("(stale info)")
}

fn success_notification(message: SharedString, action: Option<SuccessAction>) -> Notification {
    let notification = Notification::success(message);
    let Some(action) = action else {
        return notification;
    };
    let (id, label, dispatched): (&'static str, &'static str, Box<dyn gpui_kit::Action>) =
        match action {
            SuccessAction::Undo => ("notification-undo", "Undo", Box::new(crate::UndoOperation)),
            SuccessAction::Redo => ("notification-redo", "Redo", Box::new(crate::RedoOperation)),
            SuccessAction::Open(path) => (
                "notification-open",
                "Open",
                Box::new(crate::OpenRecentRepository { path }),
            ),
        };
    notification
        .action(move |_, _, cx| {
            let dispatched = dispatched.boxed_clone();
            Button::new(id)
                .small()
                .outline()
                .label(label)
                .on_click(cx.listener(move |notification, _, window, cx| {
                    window.dispatch_action(dispatched.boxed_clone(), cx);
                    notification.dismiss(window, cx);
                }))
        })
        .autohide(true)
}

fn push_failure(label: SharedString, error: &OperationError, window: &mut Window, cx: &mut App) {
    let profile_name = AppServices::global(cx).active_profile().name.clone();
    let message = failure_message(error, &profile_name);
    let mut notification = Notification::error(message)
        .title(label.clone())
        .autohide(false);
    if error.kind == Some(CommandErrorKind::HashMismatch) {
        let target = ryft_git::object_format_name(ryft_git::other_object_format(
            error.object_format.unwrap_or(ryft_git::ObjectFormat::Sha1),
        ));
        notification = notification.action(move |_, _, cx| {
            Button::new("notification-convert")
                .small()
                .primary()
                .label(format!("Convert to {target}"))
                .on_click(cx.listener(|notification, _, window, cx| {
                    window.dispatch_action(Box::new(crate::ConvertRepository), cx);
                    notification.dismiss(window, cx);
                }))
        });
    } else if error.kind == Some(CommandErrorKind::UnrelatedHistories) {
        notification = notification.action(|_, _, cx| {
            Button::new("notification-combine")
                .small()
                .primary()
                .label("Combine Histories")
                .on_click(cx.listener(|notification, _, window, cx| {
                    window.dispatch_action(Box::new(crate::CombineHistories), cx);
                    notification.dismiss(window, cx);
                }))
        });
    } else if error.kind == Some(CommandErrorKind::Rejected) && !lease_expired(error) {
        notification = notification.action(|_, _, cx| {
            Button::new("notification-pull")
                .small()
                .primary()
                .label("Pull")
                .on_click(cx.listener(|notification, _, window, cx| {
                    window.dispatch_action(Box::new(crate::Pull), cx);
                    notification.dismiss(window, cx);
                }))
        });
    } else if error.kind == Some(CommandErrorKind::Signing) {
        notification = notification.action(|_, _, cx| {
            Button::new("notification-signing-settings")
                .small()
                .outline()
                .label("Signing Settings")
                .on_click(cx.listener(|notification, _, window, cx| {
                    window.dispatch_action(Box::new(crate::ManageProfiles), cx);
                    notification.dismiss(window, cx);
                }))
        });
    } else if let Some(sign_in) = &error.github_sign_in {
        let label = match sign_in {
            GitHubSignIn::SignedIn(_) => "Sign In Again",
            GitHubSignIn::SignedOut => "Sign In to GitHub",
        };
        notification = notification.action(move |_, _, cx| {
            Button::new("notification-sign-in")
                .small()
                .primary()
                .label(label)
                .on_click(cx.listener(|notification, _, window, cx| {
                    window.dispatch_action(Box::new(crate::SignInToGitHub), cx);
                    notification.dismiss(window, cx);
                }))
        });
    } else {
        let details: SharedString = error.details.clone().into();
        notification = notification.action(move |_, _, cx| {
            let details = details.clone();
            let title = label.clone();
            Button::new("notification-details")
                .small()
                .outline()
                .label("Details")
                .on_click(cx.listener(move |_, _, window, cx| {
                    show_details(title.clone(), details.clone(), window, cx)
                }))
        });
    }
    window.push_notification(notification, cx);
}

pub(crate) fn show_details(
    title: SharedString,
    details: SharedString,
    window: &mut Window,
    cx: &mut App,
) {
    window.open_dialog(cx, move |dialog, _, cx| {
        dialog
            .title(title.clone())
            .w(px(640.))
            .child(
                div()
                    .id("error-details")
                    .max_h(px(360.))
                    .overflow_y_scroll()
                    .p_2()
                    .rounded(cx.theme().radius)
                    .bg(cx.theme().muted)
                    .font_family(cx.theme().mono_font_family.clone())
                    .text_xs()
                    .child(details.clone()),
            )
            .footer(DialogFooter::new().child(
                DialogClose::new().child(Button::new("details-close").outline().label("Close")),
            ))
    });
}

fn profile_chip(profile: &Profile, cx: &App) -> impl IntoElement {
    h_flex()
        .gap_1p5()
        .px_2()
        .py_0p5()
        .rounded(cx.theme().radius)
        .bg(cx.theme().secondary)
        .text_xs()
        .child(github::profile_avatar(profile, px(14.), cx))
        .child(match &profile.github {
            Some(account) => format!("{} · @{}", profile.name, account.login),
            None => profile.name.clone(),
        })
}

pub fn color_dot(color: u8) -> impl IntoElement {
    div()
        .flex_none()
        .size(px(10.))
        .rounded_full()
        .bg(lane_color(color))
}

/// A group of controls in the title bar. The title bar is a window drag
/// area. On macOS and Linux it moves the window itself once a press turns
/// into a drag, so a press on a control still clicks. On Windows the system
/// takes every press on the area for a window move and swallows the
/// mouse-up: the control stays pressed and never fires. There the group
/// occludes the bar, which leaves its controls ordinary client area.
/// `block_mouse_except_scroll` wouldn't do, since the platform's hit test
/// still finds the drag area behind it.
fn title_bar_controls() -> Div {
    h_flex().when(cfg!(target_os = "windows"), |this| this.occlude())
}

/// The window shell around the sign-in screen and the setup assistant, which
/// stand in for the whole workspace.
fn render_gate(content: AnyElement, cx: &App) -> AnyElement {
    v_flex()
        .id("workspace")
        .size_full()
        .bg(cx.theme().background)
        .text_color(cx.theme().foreground)
        // The same height as the workspace's bar, which the window's traffic
        // lights are centered in.
        .child(TitleBar::new().h(TITLE_BAR_HEIGHT).child(div()))
        .child(div().flex_1().min_h_0().child(content))
        .into_any_element()
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(sign_in) = &self.sign_in {
            return render_gate(sign_in.clone().into_any_element(), cx);
        }
        if let Some(onboarding) = &self.onboarding {
            return render_gate(onboarding.clone().into_any_element(), cx);
        }
        let body = match self.active_project() {
            Some(project) => self.render_project(project, cx).into_any_element(),
            None => self.render_welcome(window, cx).into_any_element(),
        };
        v_flex()
            .id("workspace")
            .key_context("Workspace")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .on_action(
                cx.listener(|this, _: &OpenRepository, window, cx| this.prompt_open(window, cx)),
            )
            .on_action(cx.listener(|this, _: &ToggleSidebar, _, cx| this.toggle_sidebar(cx)))
            .on_action(cx.listener(|this, _: &FocusGraph, window, cx| {
                if let Some(project) = this.active_project() {
                    let focus = project.graph.read(cx).focus_handle().clone();
                    focus.focus(window, cx);
                }
            }))
            .on_action(
                cx.listener(|this, _: &crate::FocusSearch, window, cx| {
                    this.focus_search(window, cx)
                }),
            )
            .on_action(cx.listener(|this, _: &crate::Refresh, _, cx| {
                if let Some(project) = this.active_project() {
                    project.repository.update(cx, |repository, cx| {
                        repository.refresh(RefreshScope::ALL, cx)
                    });
                    project.github.update(cx, |github, cx| github.refresh(cx));
                }
            }))
            .on_action(cx.listener(|this, _: &crate::NewBranch, window, cx| {
                this.open_new_branch(None, None, window, cx)
            }))
            .on_action(
                cx.listener(|this, action: &crate::NewBranchAt, window, cx| {
                    let start = BranchStart {
                        reference: action.reference.to_string(),
                        label: action.label.clone(),
                    };
                    this.open_new_branch(Some(start), None, window, cx)
                }),
            )
            .on_action(
                cx.listener(|this, action: &crate::CreateTagAt, window, cx| {
                    this.create_tag_at(&action.oid, window, cx)
                }),
            )
            .on_action(cx.listener(|this, action: &crate::ResetTo, window, cx| {
                this.reset_to(&action.oid, action.mode, window, cx)
            }))
            .on_action(cx.listener(|this, _: &crate::UndoLastCommit, window, cx| {
                this.undo_last_commit(window, cx)
            }))
            .on_action(
                cx.listener(|this, _: &crate::ShowReflog, window, cx| this.show_reflog(window, cx)),
            )
            .on_action(cx.listener(|this, _: &crate::UndoOperation, window, cx| {
                this.undo_or_redo(false, window, cx)
            }))
            .on_action(cx.listener(|this, _: &crate::RedoOperation, window, cx| {
                this.undo_or_redo(true, window, cx)
            }))
            .on_action(
                cx.listener(|this, action: &crate::CreateBranchForIssue, window, cx| {
                    let Some(project) = this.active_project() else {
                        return;
                    };
                    let name =
                        project.github.read(cx).issue(action.number).map(|issue| {
                            github_view::issue_branch_name(issue.number, &issue.title)
                        });
                    this.open_new_branch(None, name, window, cx)
                }),
            )
            .on_action(
                cx.listener(|this, action: &crate::InspectFile, window, cx| {
                    if let Some(project) = this.active_project() {
                        let inspection = FileInspection {
                            path: action.path.to_string(),
                            blame: action.blame,
                        };
                        project.repository.update(cx, |repository, cx| {
                            repository.inspect_file(Some(inspection), cx)
                        });
                        let focus = project.file_view.read(cx).focus_handle().clone();
                        focus.focus(window, cx);
                    }
                }),
            )
            .on_action(cx.listener(|this, action: &crate::PushTag, window, cx| {
                this.push_tag(action.name.to_string(), window, cx)
            }))
            .on_action(
                cx.listener(|this, action: &crate::DeleteTagPrompt, window, cx| {
                    this.delete_tag(action.name.to_string(), false, window, cx)
                }),
            )
            .on_action(
                cx.listener(|this, action: &crate::DeleteRemoteTagPrompt, window, cx| {
                    this.delete_tag(action.name.to_string(), true, window, cx)
                }),
            )
            .on_action(cx.listener(|this, action: &crate::CheckoutBranch, _, cx| {
                this.run(
                    Operation::Switch(SwitchTarget::Local(action.name.to_string())),
                    cx,
                )
            }))
            .on_action(
                cx.listener(|this, action: &crate::CheckoutRemoteBranch, _, cx| {
                    this.checkout_remote(action.remote.to_string(), action.branch.to_string(), cx)
                }),
            )
            .on_action(
                cx.listener(|this, action: &crate::CheckoutCommit, window, cx| {
                    match ryft_git::parse_oid(&action.oid) {
                        Ok(oid) => this.run(Operation::Switch(SwitchTarget::Detached(oid)), cx),
                        Err(error) => window.push_notification(
                            Notification::error(error.to_string()).title("Couldn't check out"),
                            cx,
                        ),
                    }
                }),
            )
            .on_action(
                cx.listener(|this, action: &crate::RenameBranchPrompt, window, cx| {
                    if let Some(repository) = this.repository().cloned() {
                        dialogs::open_rename_branch(
                            repository,
                            action.name.to_string(),
                            window,
                            cx,
                        );
                    }
                }),
            )
            .on_action(
                cx.listener(|this, action: &crate::DeleteBranchPrompt, window, cx| {
                    if let Some(repository) = this.repository().cloned() {
                        dialogs::confirm_delete_branch(
                            repository,
                            action.name.to_string(),
                            window,
                            cx,
                        );
                    }
                }),
            )
            .on_action(cx.listener(
                |this, action: &crate::DeleteRemoteBranchPrompt, window, cx| {
                    if let Some(repository) = this.repository().cloned() {
                        dialogs::confirm_delete_remote_branch(
                            repository,
                            action.remote.to_string(),
                            action.branch.to_string(),
                            window,
                            cx,
                        );
                    }
                },
            ))
            .on_action(cx.listener(|_, action: &crate::CopyText, window, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(action.text.to_string()));
                window.push_notification("Copied", cx);
            }))
            .on_action(cx.listener(|this, _: &crate::StageAll, _, cx| {
                if let Some(repository) = this.repository() {
                    repository.update(cx, |repository, cx| {
                        repository.run(ryft_git::Operation::StageAll, cx)
                    });
                }
            }))
            .on_action(cx.listener(|this, _: &crate::CommandPalette, window, cx| {
                this.open_command_palette("", window, cx)
            }))
            .on_action(cx.listener(|this, _: &crate::SwitchProfile, window, cx| {
                this.open_command_palette("Profile: ", window, cx)
            }))
            .on_action(
                cx.listener(|this, _: &crate::StashChanges, window, cx| {
                    this.open_stash(window, cx)
                }),
            )
            .on_action(cx.listener(|this, _: &crate::PopStash, _, cx| this.pop_stash(cx)))
            .on_action(cx.listener(|this, action: &crate::StashAt, window, cx| {
                this.stash_at(action.index, action.kind, window, cx)
            }))
            .on_action(
                cx.listener(|this, action: &crate::MergeBranch, window, cx| {
                    this.merge_branch(action.name.to_string(), window, cx)
                }),
            )
            .on_action(
                cx.listener(|this, action: &crate::CompareWithHead, window, cx| {
                    this.compare_with_head(&action.oid, false, window, cx)
                }),
            )
            .on_action(
                cx.listener(|this, action: &crate::CompareBranchChanges, window, cx| {
                    this.compare_with_head(&action.base, true, window, cx)
                }),
            )
            .on_action(cx.listener(|this, action: &crate::DropBranch, window, cx| {
                this.drop_branch(action, window, cx)
            }))
            .on_action(
                cx.listener(|this, action: &crate::RebaseOntoBranch, window, cx| {
                    this.rebase_onto(action.name.to_string(), window, cx)
                }),
            )
            .on_action(
                cx.listener(|this, action: &crate::CherryPickCommit, window, cx| {
                    this.pick_or_revert(&action.oid, false, window, cx)
                }),
            )
            .on_action(
                cx.listener(|this, action: &crate::RevertCommit, window, cx| {
                    this.pick_or_revert(&action.oid, true, window, cx)
                }),
            )
            .on_action(
                cx.listener(|this, action: &crate::InteractiveRebaseFrom, window, cx| {
                    this.interactive_rebase_from(&action.oid, window, cx)
                }),
            )
            .on_action(cx.listener(|this, action: &crate::EditCommit, window, cx| {
                this.edit_commit(&action.oid, action.edit, window, cx)
            }))
            .on_action(
                cx.listener(|this, action: &crate::EditCommits, window, cx| {
                    this.edit_commits(&action.oids, action.edit, window, cx)
                }),
            )
            .on_action(
                cx.listener(|this, _: &crate::RepositorySettings, window, cx| {
                    if let Some(repository) = this.repository().cloned() {
                        repository_settings::open_repository_settings(repository, window, cx);
                    }
                }),
            )
            .on_action(cx.listener(|this, _: &crate::OpenInTerminal, window, cx| {
                if let Some(repository) = this.repository() {
                    let workdir = repository.read(cx).workdir().to_path_buf();
                    crate::external_tools::open_terminal(workdir, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &crate::Fetch, _, cx| this.fetch(cx)))
            .on_action(cx.listener(|this, _: &crate::Pull, window, cx| this.pull(None, window, cx)))
            .on_action(
                cx.listener(|this, action: &crate::PullWithMode, window, cx| {
                    this.pull(Some(action.mode), window, cx)
                }),
            )
            .on_action(cx.listener(|this, _: &crate::Push, window, cx| this.push(None, window, cx)))
            .on_action(cx.listener(|this, action: &crate::PushBranch, window, cx| {
                this.push(Some(action.name.to_string()), window, cx)
            }))
            .on_action(
                cx.listener(|this, action: &crate::ForcePushBranch, window, cx| {
                    let branch = action.name.as_ref().map(|name| name.to_string());
                    this.force_push(branch, window, cx)
                }),
            )
            .on_action(cx.listener(|_, _: &CloneRepository, window, cx| {
                dialogs::open_clone(cx.entity().downgrade(), window, cx)
            }))
            .on_action(
                cx.listener(|this, _: &crate::SwitchRepository, window, cx| {
                    this.open_command_palette("Repository: ", window, cx)
                }),
            )
            .on_action(
                cx.listener(|this, action: &crate::OpenRecentRepository, window, cx| {
                    this.open_path(
                        PathBuf::from(action.path.as_ref()),
                        RepositorySource::Recent,
                        window,
                        cx,
                    )
                }),
            )
            .on_action(cx.listener(|_, action: &crate::RevealPath, _, cx| {
                cx.reveal_path(Path::new(action.path.as_ref()))
            }))
            .on_action(cx.listener(|this, _: &crate::UpdateSubmodules, _, cx| {
                this.run(Operation::SubmoduleUpdate { paths: Vec::new() }, cx)
            }))
            .on_action(cx.listener(|this, action: &crate::UpdateSubmodule, _, cx| {
                this.run(
                    Operation::SubmoduleUpdate {
                        paths: vec![action.path.to_string()],
                    },
                    cx,
                )
            }))
            .on_action(
                cx.listener(|this, action: &crate::NewWorktree, window, cx| {
                    if let Some(repository) = this.repository().cloned() {
                        dialogs::open_new_worktree(repository, action.branch.clone(), window, cx);
                    }
                }),
            )
            .on_action(
                cx.listener(|this, action: &crate::RemoveWorktreePrompt, window, cx| {
                    let path = action.path.to_string();
                    this.confirm_run(
                        dialogs::Confirmation::new(
                            format!("Remove the worktree at {path}?"),
                            "Remove",
                        )
                        .description("The folder is deleted. Its branch stays.")
                        .danger(),
                        Operation::RemoveWorktree {
                            path: PathBuf::from(path),
                            force: false,
                        },
                        window,
                        cx,
                    )
                }),
            )
            .on_action(
                cx.listener(|this, _: &crate::ConvertRepository, window, cx| {
                    this.convert_repository(window, cx)
                }),
            )
            .on_action(
                cx.listener(|this, _: &crate::CombineHistories, _, cx| this.combine_histories(cx)),
            )
            .on_action(cx.listener(|this, _: &crate::PruneWorktrees, _, cx| {
                this.run(Operation::PruneWorktrees, cx)
            }))
            .on_action(cx.listener(|this, _: &crate::PullLfsFiles, window, cx| {
                if AppServices::global(cx).git_lfs.is_some() {
                    this.run(Operation::LfsPull, cx);
                } else {
                    window.push_notification(Notification::warning("Install Git LFS first."), cx);
                }
            }))
            .on_action(cx.listener(|_, _: &crate::SignInToGitHub, window, cx| {
                github::sign_in_active_profile(window, cx)
            }))
            .on_action(
                cx.listener(|this, action: &crate::CheckoutPullRequest, _, cx| {
                    if let Some(project) = this.active_project() {
                        github_view::checkout_pull_request(
                            &project.repository,
                            &project.github,
                            action.number,
                            cx,
                        );
                    }
                }),
            )
            .on_action(
                cx.listener(|this, action: &crate::CreatePullRequest, window, cx| {
                    if let Some(project) = this.active_project() {
                        let branch = (!action.branch.is_empty()).then(|| action.branch.to_string());
                        github_view::open_create_pull_request(
                            project.repository.clone(),
                            project.github.clone(),
                            branch,
                            window,
                            cx,
                        );
                    }
                }),
            )
            .on_action(
                cx.listener(|this, action: &crate::ControlWorkflowRun, _, cx| {
                    if let Some(project) = this.active_project() {
                        project.github.update(cx, |github, cx| {
                            github.control_run(action.id, action.control, cx)
                        });
                    }
                }),
            )
            .on_action(
                cx.listener(|this, _: &InitRepository, window, cx| this.prompt_init(window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &crate::NewTab, window, cx| this.show_home(window, cx)),
            )
            .on_action(cx.listener(|this, _: &crate::CloseTab, window, cx| {
                if let Some(ix) = this.active {
                    this.close_tab(ix, window, cx);
                }
            }))
            .on_action(
                cx.listener(|this, _: &crate::NextTab, window, cx| this.step_tab(1, window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &crate::PreviousTab, window, cx| {
                    this.step_tab(-1, window, cx)
                }),
            )
            .child(
                TitleBar::new()
                    .h(TITLE_BAR_HEIGHT)
                    .child(self.render_title_bar(window, cx)),
            )
            .children(self.render_tabs(cx))
            .child(div().flex_1().min_h_0().child(body))
            .child(self.render_status_bar(cx))
            .into_any_element()
    }
}

pub fn workdir_label(path: &Path) -> String {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    match home.and_then(|home| path.strip_prefix(home).ok().map(Path::to_path_buf)) {
        Some(relative) if relative.as_os_str().is_empty() => "~".to_string(),
        Some(relative) => format!("~/{}", relative.display()),
        None => path.display().to_string(),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::{path::Path, sync::Arc, time::Duration};

    use gpui_kit::{
        AnyWindowHandle, App, AppContext as _, Entity, Modifiers, MouseButton, MouseDownEvent,
        PlatformInput, TestAppContext, Window, WindowOptions,
        component::WindowExt as _,
        test::{TestAppContextExt as _, TestWindowExt as _},
    };
    use ryft_config::{ConfigStore, MemorySecretStore, OpenTabs, Profile, RyftAccount};
    use ryft_git::{GitCli, Operation, test_support::TestRepo};
    use ryft_telemetry::event::RepositorySource;

    use super::{AppServices, Workspace, init, restored_bounds};
    use crate::keyed_id;

    #[test]
    fn restored_bounds_keep_only_usable_frames() {
        use gpui_kit::{Bounds, WindowBounds, point, px, size};
        use ryft_config::WindowPlacement;

        let displays = [Bounds {
            origin: point(px(0.), px(0.)),
            size: size(px(1920.), px(1080.)),
        }];
        let placement = WindowPlacement {
            x: 100.,
            y: 50.,
            width: 1280.,
            height: 800.,
            maximized: false,
        };
        let expected = Bounds {
            origin: point(px(100.), px(50.)),
            size: size(px(1280.), px(800.)),
        };
        assert_eq!(
            restored_bounds(&placement, &displays),
            Some(WindowBounds::Windowed(expected))
        );
        let maximized = WindowPlacement {
            maximized: true,
            ..placement
        };
        assert_eq!(
            restored_bounds(&maximized, &displays),
            Some(WindowBounds::Maximized(expected))
        );
        let off_screen = WindowPlacement {
            x: 4000.,
            y: 3000.,
            ..placement
        };
        assert_eq!(restored_bounds(&off_screen, &displays), None);
        let narrow = WindowPlacement {
            width: 900.,
            ..placement
        };
        assert!(restored_bounds(&narrow, &displays).is_some());
        let too_narrow = WindowPlacement {
            width: 700.,
            ..placement
        };
        assert_eq!(restored_bounds(&too_narrow, &displays), None);
    }

    pub(crate) const PROFILE_NAME: &str = "UI Tester";
    pub(crate) const PROFILE_EMAIL: &str = "ui@ryft.dev";

    pub(crate) fn init_test_app(config_dir: &Path, cx: &mut App) {
        gpui_kit::init(cx);
        let (services, _) = AppServices::load(
            ConfigStore::at(config_dir.to_path_buf()),
            Arc::new(MemorySecretStore::default()),
        );
        init(services, cx);
        AppServices::update_state(cx, |state| {
            state.onboarding_completed = true;
            state.ryft_account = Some(RyftAccount {
                id: 1,
                name: PROFILE_NAME.into(),
                login: "ui-tester".into(),
                avatar_url: None,
                verified_at: chrono::Utc::now().timestamp(),
            });
        });
        let git = GitCli::detect(None, None).ok();
        let services = cx.global_mut::<AppServices>();
        services.signing_tools = git
            .as_ref()
            .map(ryft_git::SigningTools::detect)
            .unwrap_or_default();
        services.git = git;
        AppServices::update_profiles(cx, |profiles, _| {
            for profile in &mut profiles.profiles {
                profile.author_name = PROFILE_NAME.into();
                profile.author_email = PROFILE_EMAIL.into();
            }
        });
    }

    pub(crate) fn open_workspace(
        repo: &TestRepo,
        cx: &mut TestAppContext,
    ) -> (AnyWindowHandle, Entity<Workspace>) {
        let path = repo.workdir().to_path_buf();
        cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| Workspace::new(Some(path), Vec::new(), window, cx))
            })
            .unwrap()
        })
    }

    #[gpui_kit::test]
    async fn stage_and_commit_through_the_ui(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let config_dir = tempfile::tempdir().unwrap();
        cx.update(|cx| init_test_app(config_dir.path(), cx));
        let repo = TestRepo::new().unwrap();
        repo.write("a.txt", "one\n").unwrap();
        repo.commit_all("Initial").unwrap();
        repo.write("a.txt", "one\ntwo\n").unwrap();

        let (handle, _workspace) = open_workspace(&repo, cx);
        let timeout = Duration::from_secs(30);
        cx.wait_for(handle, timeout, |window, _| {
            window.try_find(keyed_id("stage-file", "a.txt")).is_some()
        })
        .await;
        cx.update_window(handle, |_, window, cx| {
            window.click(keyed_id("stage-file", "a.txt"), cx)
        })
        .unwrap();
        cx.wait_for(handle, timeout, |window, _| {
            window.try_find(keyed_id("unstage-file", "a.txt")).is_some()
        })
        .await;
        cx.update_window(handle, |_, window, cx| {
            window.click("commit-summary", cx);
            window.input("Add a second line", cx);
        })
        .unwrap();
        cx.wait_for(handle, timeout, |window, _| {
            window.find("commit-button").disabled() != Some(true)
        })
        .await;
        cx.update_window(handle, |_, window, cx| window.click("commit-button", cx))
            .unwrap();
        cx.wait_for(handle, timeout, |window, _| {
            window.try_find("wip-row").is_none()
        })
        .await;
        assert_eq!(
            repo.git(&["log", "-1", "--format=%an <%ae>|%s"])
                .unwrap()
                .trim(),
            format!("{PROFILE_NAME} <{PROFILE_EMAIL}>|Add a second line")
        );
    }

    #[gpui_kit::test]
    async fn undo_and_redo_a_commit(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let config_dir = tempfile::tempdir().unwrap();
        cx.update(|cx| init_test_app(config_dir.path(), cx));
        let repo = TestRepo::new().unwrap();
        repo.write("a.txt", "one\n").unwrap();
        let first = repo.commit_all("Initial").unwrap();
        repo.write("a.txt", "one\ntwo\n").unwrap();
        repo.git(&["add", "a.txt"]).unwrap();

        let (handle, workspace) = open_workspace(&repo, cx);
        let timeout = Duration::from_secs(30);
        cx.wait_for(handle, timeout, |window, _| {
            window
                .try_find(keyed_id("commit-row", first.to_string()))
                .is_some()
        })
        .await;
        let repository = cx.update(|cx| workspace.read(cx).repository().cloned().unwrap());
        cx.update(|cx| {
            repository.update(cx, |repository, cx| {
                repository.run(
                    Operation::Commit {
                        message: "Second".into(),
                        amend: false,
                    },
                    cx,
                )
            })
        });
        cx.wait_for(handle, timeout, |_, cx| {
            repository.read(cx).undo_label().is_some()
        })
        .await;
        let second = repo.head().unwrap();
        assert_ne!(second, first);

        cx.update_window(handle, |_, window, cx| {
            window.dispatch_action(Box::new(crate::UndoOperation), cx)
        })
        .unwrap();
        cx.wait_for(handle, timeout, |_, cx| {
            repo.head().unwrap() == first
                && repository
                    .read(cx)
                    .status()
                    .staged
                    .iter()
                    .any(|entry| entry.path == "a.txt")
                && repository.read(cx).redo_label().is_some()
        })
        .await;

        cx.update_window(handle, |_, window, cx| {
            window.dispatch_action(Box::new(crate::RedoOperation), cx)
        })
        .unwrap();
        cx.wait_for(handle, timeout, |_, _| repo.head().unwrap() == second)
            .await;
    }

    #[gpui_kit::test]
    async fn external_edits_refresh_the_working_tree(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let config_dir = tempfile::tempdir().unwrap();
        cx.update(|cx| init_test_app(config_dir.path(), cx));
        let repo = TestRepo::new().unwrap();
        repo.write("a.txt", "one\n").unwrap();
        repo.commit_all("Initial").unwrap();

        let (handle, _workspace) = open_workspace(&repo, cx);
        let timeout = Duration::from_secs(30);
        cx.wait_for(handle, timeout, |window, _| {
            window
                .try_find(keyed_id("commit-row", repo.head().unwrap().to_string()))
                .is_some()
        })
        .await;
        assert!(
            cx.update_window(handle, |_, window, _| window.try_find("wip-row").is_none())
                .unwrap()
        );

        repo.write("b.txt", "edited outside Ryft\n").unwrap();
        cx.wait_for(handle, timeout, |window, _| {
            window.try_find("wip-row").is_some()
        })
        .await;
    }

    #[gpui_kit::test]
    async fn new_branch_dialog_validates_and_creates_the_branch(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let config_dir = tempfile::tempdir().unwrap();
        cx.update(|cx| init_test_app(config_dir.path(), cx));
        let repo = TestRepo::new().unwrap();
        repo.write("a.txt", "one\n").unwrap();
        let head = repo.commit_all("Initial").unwrap();

        let (handle, workspace) = open_workspace(&repo, cx);
        let timeout = Duration::from_secs(30);
        cx.wait_for(handle, timeout, |window, _| {
            window
                .try_find(keyed_id("commit-row", head.to_string()))
                .is_some()
        })
        .await;
        cx.update_window(handle, |_, window, cx| {
            window.dispatch_action(Box::new(crate::NewBranch), cx)
        })
        .unwrap();
        cx.wait_for(handle, timeout, |window, _| {
            window.try_find("new-branch-name").is_some()
        })
        .await;
        cx.update_window(handle, |_, window, cx| {
            window.click("new-branch-name", cx);
            window.input("bad name", cx);
            window.click("dialog-ok", cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert!(
            cx.update_window(handle, |_, window, _| window
                .try_find("new-branch-name")
                .is_some())
                .unwrap(),
            "an invalid name keeps the dialog open"
        );
        cx.update_window(handle, |_, window, cx| {
            window.click("new-branch-name", cx);
            for _ in 0.."bad name".len() {
                window.press("backspace", cx);
            }
            window.input("feature/ui", cx);
            window.click("dialog-ok", cx);
        })
        .unwrap();
        cx.wait_for(handle, timeout, |window, _| {
            window
                .try_find(keyed_id("branch-item", "refs/heads/feature/ui"))
                .is_some()
        })
        .await;
        cx.update(|cx| {
            let repository = workspace.read(cx).repository().unwrap().read(cx);
            assert_eq!(
                repository
                    .snapshot()
                    .and_then(|snapshot| snapshot.head_branch().map(str::to_string)),
                Some("feature/ui".to_string())
            );
        });
    }

    #[gpui_kit::test]
    async fn git_workflow_reflog_recovers_an_abandoned_commit(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let config_dir = tempfile::tempdir().unwrap();
        cx.update(|cx| init_test_app(config_dir.path(), cx));
        let repo = TestRepo::new().unwrap();
        repo.write("a.txt", "one\n").unwrap();
        let main = repo.commit_all("Initial").unwrap();
        repo.git(&["switch", "-q", "--detach"]).unwrap();
        repo.write("lost.txt", "lost work\n").unwrap();
        let abandoned = repo.commit_all("Abandoned work").unwrap();
        repo.git(&["switch", "-q", "main"]).unwrap();
        repo.write("a.txt", "uncommitted\n").unwrap();
        let index = ryft_git::head_reflog(repo.workdir())
            .unwrap()
            .into_iter()
            .find(|entry| entry.oid == abandoned)
            .unwrap()
            .index;

        let (handle, _workspace) = open_workspace(&repo, cx);
        let timeout = Duration::from_secs(30);
        cx.wait_for(handle, timeout, |window, _| {
            window
                .try_find(keyed_id("commit-row", main.to_string()))
                .is_some()
        })
        .await;
        cx.update_window(handle, |_, window, cx| {
            window.dispatch_action(Box::new(crate::ShowReflog), cx)
        })
        .unwrap();
        let entry = keyed_id("reflog-entry", index.to_string());
        cx.wait_for(handle, timeout, |window, _| {
            window.try_find(entry.clone()).is_some()
        })
        .await;
        cx.update_window(handle, |_, window, cx| window.click(entry.clone(), cx))
            .unwrap();
        cx.wait_for(handle, timeout, |window, _| {
            window.try_find("new-branch-name").is_some()
        })
        .await;
        cx.update_window(handle, |_, window, _| {
            assert!(window.try_find("new-branch-checkout").is_none());
        })
        .unwrap();
        // HEAD moves after the pick: the branch still starts at the commit
        // that was picked, not at whatever `HEAD@{n}` names now.
        repo.git(&["switch", "-q", "-c", "elsewhere"]).unwrap();
        let status = repo.git(&["status", "--porcelain=v2"]).unwrap();
        cx.update_window(handle, |_, window, cx| {
            window.click("new-branch-name", cx);
            window.input("rescued", cx);
            window.click("dialog-ok", cx);
        })
        .unwrap();
        cx.wait_for(handle, timeout, |_, _| {
            repo.git(&["rev-parse", "--verify", "-q", "refs/heads/rescued"])
                .is_ok_and(|oid| oid.trim() == abandoned.to_string())
        })
        .await;
        assert_eq!(repo.head().unwrap(), main);
        assert_eq!(
            repo.git(&["branch", "--show-current"]).unwrap().trim(),
            "elsewhere"
        );
        assert_eq!(repo.git(&["status", "--porcelain=v2"]).unwrap(), status);
        assert_eq!(repo.read("a.txt").unwrap(), "uncommitted\n");
    }

    fn head_upstream(workspace: &Entity<Workspace>, cx: &App) -> Option<(String, String)> {
        let snapshot = workspace
            .read(cx)
            .repository()?
            .read(cx)
            .snapshot()?
            .clone();
        snapshot
            .head_upstream()
            .map(|upstream| (upstream.remote.clone(), upstream.branch.clone()))
    }

    #[gpui_kit::test]
    async fn push_button_publishes_a_branch_without_upstream(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let config_dir = tempfile::tempdir().unwrap();
        cx.update(|cx| init_test_app(config_dir.path(), cx));
        let repo = TestRepo::new().unwrap();
        repo.write("a.txt", "one\n").unwrap();
        repo.commit_all("Initial").unwrap();
        let remote = repo.bare_remote().unwrap();
        repo.git(&["switch", "-q", "-c", "topic"]).unwrap();
        repo.write("a.txt", "one\ntwo\n").unwrap();
        let head = repo.commit_all("Topic work").unwrap();

        let (handle, workspace) = open_workspace(&repo, cx);
        let timeout = Duration::from_secs(30);
        cx.wait_for(handle, timeout, |window, _| {
            window
                .try_find(keyed_id("commit-row", head.to_string()))
                .is_some()
        })
        .await;
        cx.update_window(handle, |_, window, cx| window.click("push-button", cx))
            .unwrap();
        cx.wait_for(handle, timeout, |_, cx| {
            head_upstream(&workspace, cx).is_some()
        })
        .await;
        cx.update(|cx| {
            assert_eq!(
                head_upstream(&workspace, cx),
                Some(("origin".to_string(), "topic".to_string()))
            )
        });
        assert_eq!(
            remote.git(&["rev-parse", "topic"]).unwrap().trim(),
            head.to_string()
        );
    }

    #[gpui_kit::test]
    async fn git_workflow_force_push_shows_the_replaced_commits_before_pushing(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        let config_dir = tempfile::tempdir().unwrap();
        cx.update(|cx| {
            cx.set_reduce_motion(true);
            init_test_app(config_dir.path(), cx);
        });
        let repo = TestRepo::new().unwrap();
        repo.write("a.txt", "one\n").unwrap();
        repo.commit_all("Initial").unwrap();
        let remote = repo.bare_remote().unwrap();
        repo.git(&["switch", "-q", "-c", "topic"]).unwrap();
        repo.write("a.txt", "draft\n").unwrap();
        let published = repo.commit_all("Published draft").unwrap();
        repo.git(&["push", "-q", "-u", "origin", "topic:review/topic"])
            .unwrap();
        repo.write("a.txt", "rewritten\n").unwrap();
        repo.git(&["add", "-A"]).unwrap();
        repo.git(&["commit", "-q", "--amend", "-m", "Rewritten draft"])
            .unwrap();
        let head = repo.head().unwrap();
        let remote_tip = || {
            remote
                .git(&["rev-parse", "review/topic"])
                .unwrap()
                .trim()
                .to_string()
        };

        let (handle, _workspace) = open_workspace(&repo, cx);
        let timeout = Duration::from_secs(30);
        cx.wait_for(handle, timeout, |window, _| {
            window
                .try_find(keyed_id("commit-row", head.to_string()))
                .is_some()
        })
        .await;
        let open = |cx: &mut TestAppContext| {
            cx.update_window(handle, |_, window, cx| {
                window.dispatch_action(Box::new(crate::ForcePushBranch { name: None }), cx)
            })
            .unwrap();
        };
        open(cx);
        cx.wait_for(handle, timeout, |window, _| {
            shows_text(window, "Force push topic to origin/review/topic?")
        })
        .await;
        cx.update_window(handle, |_, window, cx| {
            let short = |oid: ryft_git::Oid| oid.to_string()[..7].to_string();
            assert!(shows_text(
                window,
                &format!("{} Published draft", short(published))
            ));
            assert!(shows_text(
                window,
                &format!(
                    "topic at {} replaces origin/review/topic at {}",
                    short(head),
                    short(published)
                )
            ));
            window.click("cancel", cx);
        })
        .unwrap();
        // The cancelled confirmation is gone before the second one opens.
        cx.wait_for(handle, timeout, |window, _| window.try_find("ok").is_none())
            .await;
        assert_eq!(remote_tip(), published.to_string());

        open(cx);
        cx.wait_for(handle, timeout, |window, _| window.try_find("ok").is_some())
            .await;
        cx.update_window(handle, |_, window, cx| window.click("ok", cx))
            .unwrap();
        cx.wait_for(handle, timeout, |_, _| remote_tip() == head.to_string())
            .await;
        assert!(
            remote
                .git(&["branch", "--list", "topic"])
                .unwrap()
                .trim()
                .is_empty()
        );
    }

    #[gpui_kit::test]
    async fn fetch_on_open_updates_remote_branches_silently(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let config_dir = tempfile::tempdir().unwrap();
        cx.update(|cx| {
            init_test_app(config_dir.path(), cx);
            AppServices::update_settings(cx, |settings| settings.fetch_on_open = true);
        });
        let repo = TestRepo::new().unwrap();
        repo.write("a.txt", "one\n").unwrap();
        repo.commit_all("Initial").unwrap();
        let remote = repo.bare_remote().unwrap();
        repo.git(&["push", "-q", "-u", "origin", "main"]).unwrap();
        let other = repo.clone_from(&remote.remote_url()).unwrap();
        other.write("a.txt", "one\nfrom other\n").unwrap();
        let pushed = other.commit_all("Other work").unwrap();
        other.git(&["push", "-q"]).unwrap();

        let (handle, workspace) = open_workspace(&repo, cx);
        let remote_main = |cx: &App| {
            let repository = workspace.read(cx).repository()?.read(cx);
            repository
                .snapshot()?
                .remote_branches
                .iter()
                .find(|branch| branch.remote == "origin" && branch.name == "main")
                .map(|branch| branch.oid)
        };
        cx.wait_for(handle, Duration::from_secs(30), |_, cx| {
            remote_main(cx) == Some(pushed)
        })
        .await;
        cx.update(|cx| {
            let repository = workspace.read(cx).repository().unwrap().read(cx);
            assert!(repository.operation().is_none());
            assert!(repository.background_error().is_none());
        });
    }

    #[gpui_kit::test]
    async fn clone_dialog_derives_the_name_and_opens_the_clone(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let config_dir = tempfile::tempdir().unwrap();
        let clones = tempfile::tempdir().unwrap();
        cx.update(|cx| {
            init_test_app(config_dir.path(), cx);
            let clone_directory = clones.path().to_path_buf();
            AppServices::update_profiles(cx, |profiles, _| {
                for profile in &mut profiles.profiles {
                    profile.clone_directory = Some(clone_directory.clone());
                }
            });
        });
        let source = TestRepo::new().unwrap();
        source.write("a.txt", "one\n").unwrap();
        source.commit_all("Initial").unwrap();
        let remote = source.bare_remote().unwrap();
        source.git(&["push", "-q", "origin", "main"]).unwrap();

        let (handle, workspace) = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| Workspace::new(None, Vec::new(), window, cx))
            })
            .unwrap()
        });
        let timeout = Duration::from_secs(30);
        cx.update_window(handle, |_, window, cx| {
            window.dispatch_action(Box::new(crate::CloneRepository), cx)
        })
        .unwrap();
        cx.wait_for(handle, timeout, |window, _| {
            window.try_find("clone-url").is_some()
        })
        .await;
        let url = remote.remote_url();
        cx.update_window(handle, |_, window, cx| {
            window.click("clone-url", cx);
            window.input(&url, cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle, |_, window, cx| window.click("dialog-ok", cx))
            .unwrap();
        cx.wait_for(handle, timeout, |_, cx| {
            workspace.read(cx).repository().is_some_and(|repository| {
                repository.read(cx).workdir().file_name() == Some("remote".as_ref())
            })
        })
        .await;
        assert!(clones.path().join("remote").join("a.txt").exists());
    }

    fn shows_text(window: &Window, text: &str) -> bool {
        gpui_kit::base::test_support::texts(window)
            .iter()
            .any(|snapshot| snapshot.text().contains(text))
    }

    #[gpui_kit::test]
    async fn profile_switcher_changes_the_commit_identity(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let config_dir = tempfile::tempdir().unwrap();
        let work_id = cx.update(|cx| {
            init_test_app(config_dir.path(), cx);
            let work = Profile {
                name: "Work".into(),
                author_name: "Work Person".into(),
                author_email: "work@ryft.dev".into(),
                ..Profile::default()
            };
            let id = work.id.clone();
            AppServices::update_profiles(cx, |profiles, _| profiles.profiles.push(work));
            id
        });
        let repo = TestRepo::new().unwrap();
        repo.write("a.txt", "one\n").unwrap();
        repo.commit_all("Initial").unwrap();
        repo.write("a.txt", "one\ntwo\n").unwrap();

        let (handle, _workspace) = open_workspace(&repo, cx);
        let timeout = Duration::from_secs(30);
        cx.wait_for(handle, timeout, |window, _| {
            window.try_find("wip-row").is_some()
        })
        .await;
        cx.update_window(handle, |_, window, cx| window.click("wip-row", cx))
            .unwrap();
        cx.wait_for(handle, timeout, |window, _| {
            shows_text(
                window,
                &format!("Committing as {PROFILE_NAME} <{PROFILE_EMAIL}>"),
            )
        })
        .await;
        // The repository is among the Work profile's tabs too.
        let workdir = repo.workdir().to_path_buf();
        cx.update(|cx| {
            AppServices::update_state(cx, |state| {
                state.open_tabs.insert(
                    work_id.clone(),
                    OpenTabs {
                        repositories: vec![workdir.clone()],
                        active: Some(workdir),
                    },
                );
            })
        });
        cx.update_window(handle, |_, window, cx| {
            window.dispatch_action(
                Box::new(crate::SwitchToProfile {
                    id: work_id.clone().into(),
                }),
                cx,
            )
        })
        .unwrap();
        cx.wait_for(handle, timeout, |window, _| {
            shows_text(window, "Committing as Work Person <work@ryft.dev>")
        })
        .await;
        cx.update(|cx| assert_eq!(AppServices::global(cx).active_profile().id, work_id));
    }

    #[gpui_kit::test]
    async fn identity_banner_applies_the_profile_and_disappears(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let config_dir = tempfile::tempdir().unwrap();
        cx.update(|cx| init_test_app(config_dir.path(), cx));
        let repo = TestRepo::new().unwrap();
        repo.write("a.txt", "one\n").unwrap();
        repo.commit_all("Initial").unwrap();
        repo.write("a.txt", "one\ntwo\n").unwrap();

        let (handle, _workspace) = open_workspace(&repo, cx);
        let timeout = Duration::from_secs(30);
        cx.wait_for(handle, timeout, |window, _| {
            window.try_find("wip-row").is_some()
        })
        .await;
        cx.update_window(handle, |_, window, cx| window.click("wip-row", cx))
            .unwrap();
        cx.wait_for(handle, timeout, |window, _| {
            window.try_find("identity-apply").is_some()
        })
        .await;
        cx.update_window(handle, |_, window, cx| window.click("identity-apply", cx))
            .unwrap();
        cx.wait_for(handle, timeout, |window, _| window.try_find("ok").is_some())
            .await;
        cx.update_window(handle, |_, window, cx| window.click("ok", cx))
            .unwrap();
        cx.wait_for(handle, timeout, |window, _| {
            window.try_find("identity-apply").is_none()
        })
        .await;
        assert_eq!(
            repo.git(&["config", "--local", "user.email"])
                .unwrap()
                .trim(),
            PROFILE_EMAIL
        );
    }

    #[gpui_kit::test]
    async fn command_palette_opens_with_its_shortcut(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let config_dir = tempfile::tempdir().unwrap();
        cx.update(|cx| init_test_app(config_dir.path(), cx));
        let repo = TestRepo::new().unwrap();
        repo.write("a.txt", "one\n").unwrap();
        let head = repo.commit_all("Initial").unwrap();

        let (handle, _workspace) = open_workspace(&repo, cx);
        cx.wait_for(handle, Duration::from_secs(30), |window, _| {
            window
                .try_find(keyed_id("commit-row", head.to_string()))
                .is_some()
        })
        .await;
        let palette_key = if cfg!(target_os = "macos") {
            "cmd-k"
        } else {
            "ctrl-k"
        };
        cx.update_window(handle, |_, window, cx| window.press(palette_key, cx))
            .unwrap();
        cx.wait_for(handle, Duration::from_secs(30), |window, cx| {
            window.has_active_dialog(cx) && shows_text(window, "Clone Repository…")
        })
        .await;
    }

    fn active_workdir(workspace: &Entity<Workspace>, cx: &App) -> Option<std::path::PathBuf> {
        workspace
            .read(cx)
            .repository()
            .map(|repository| repository.read(cx).workdir().to_path_buf())
    }

    #[gpui_kit::test]
    async fn tabs_open_switch_and_close(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let config_dir = tempfile::tempdir().unwrap();
        cx.update(|cx| init_test_app(config_dir.path(), cx));
        let first = TestRepo::new().unwrap();
        first.write("a.txt", "one\n").unwrap();
        first.commit_all("First").unwrap();
        let second = TestRepo::new().unwrap();
        second.write("b.txt", "two\n").unwrap();
        second.commit_all("Second").unwrap();

        let (handle, workspace) = open_workspace(&first, cx);
        let timeout = Duration::from_secs(30);
        cx.wait_for(handle, timeout, |_, cx| {
            active_workdir(&workspace, cx).as_deref() == Some(first.workdir())
        })
        .await;
        let second_path = second.workdir().to_path_buf();
        cx.update_window(handle, |_, window, cx| {
            workspace.update(cx, |workspace, cx| {
                workspace.open_path(second_path, RepositorySource::Recent, window, cx)
            })
        })
        .unwrap();
        cx.wait_for(handle, timeout, |_, cx| {
            workspace.read(cx).tab_count() == 2
                && active_workdir(&workspace, cx).as_deref() == Some(second.workdir())
        })
        .await;

        cx.update_window(handle, |_, window, cx| {
            window.dispatch_action(Box::new(crate::PreviousTab), cx)
        })
        .unwrap();
        cx.wait_for(handle, timeout, |_, cx| {
            active_workdir(&workspace, cx).as_deref() == Some(first.workdir())
        })
        .await;

        cx.update_window(handle, |_, window, cx| {
            window.dispatch_action(Box::new(crate::CloseTab), cx)
        })
        .unwrap();
        cx.wait_for(handle, timeout, |_, cx| {
            workspace.read(cx).tab_count() == 1
                && active_workdir(&workspace, cx).as_deref() == Some(second.workdir())
        })
        .await;
        let saved = cx.update(|cx| {
            let services = AppServices::global(cx);
            services.state.open_tabs[&services.active_profile().id]
                .repositories
                .clone()
        });
        assert_eq!(saved, [second.workdir().to_path_buf()]);
    }

    fn switch_to_profile(handle: AnyWindowHandle, id: &str, cx: &mut TestAppContext) {
        cx.update_window(handle, |_, window, cx| {
            window.dispatch_action(Box::new(crate::SwitchToProfile { id: id.into() }), cx)
        })
        .unwrap();
    }

    #[gpui_kit::test]
    async fn each_profile_keeps_its_own_tabs(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let config_dir = tempfile::tempdir().unwrap();
        let (personal_id, work_id) = cx.update(|cx| {
            init_test_app(config_dir.path(), cx);
            let work = Profile {
                name: "Work".into(),
                ..Profile::default()
            };
            let work_id = work.id.clone();
            AppServices::update_profiles(cx, |profiles, _| profiles.profiles.push(work));
            (AppServices::global(cx).active_profile().id.clone(), work_id)
        });
        let first = TestRepo::new().unwrap();
        first.write("a.txt", "one\n").unwrap();
        first.commit_all("First").unwrap();
        let second = TestRepo::new().unwrap();
        second.write("b.txt", "two\n").unwrap();
        second.commit_all("Second").unwrap();

        let (handle, workspace) = open_workspace(&first, cx);
        let timeout = Duration::from_secs(30);
        cx.wait_for(handle, timeout, |_, cx| {
            active_workdir(&workspace, cx).as_deref() == Some(first.workdir())
        })
        .await;

        // Work had nothing open: its tabs replace Personal's.
        switch_to_profile(handle, &work_id, cx);
        cx.wait_for(handle, timeout, |_, cx| workspace.read(cx).tab_count() == 0)
            .await;
        let second_path = second.workdir().to_path_buf();
        cx.update_window(handle, |_, window, cx| {
            workspace.update(cx, |workspace, cx| {
                workspace.open_path(second_path, RepositorySource::Recent, window, cx)
            })
        })
        .unwrap();
        cx.wait_for(handle, timeout, |_, cx| {
            active_workdir(&workspace, cx).as_deref() == Some(second.workdir())
        })
        .await;

        // Personal gets back the tabs it left.
        switch_to_profile(handle, &personal_id, cx);
        cx.wait_for(handle, timeout, |_, cx| {
            workspace.read(cx).tab_count() == 1
                && active_workdir(&workspace, cx).as_deref() == Some(first.workdir())
        })
        .await;
        let tabs = cx.update(|cx| AppServices::global(cx).state.open_tabs.clone());
        assert_eq!(
            tabs[&work_id].repositories,
            [second.workdir().to_path_buf()]
        );
        assert_eq!(
            tabs[&personal_id],
            OpenTabs {
                repositories: vec![first.workdir().to_path_buf()],
                active: Some(first.workdir().to_path_buf()),
            }
        );
    }

    #[gpui_kit::test]
    async fn open_tabs_are_restored_at_launch(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let config_dir = tempfile::tempdir().unwrap();
        let first = TestRepo::new().unwrap();
        first.write("a.txt", "one\n").unwrap();
        first.commit_all("First").unwrap();
        let second = TestRepo::new().unwrap();
        second.write("b.txt", "two\n").unwrap();
        second.commit_all("Second").unwrap();
        let tabs = vec![
            first.workdir().to_path_buf(),
            second.workdir().to_path_buf(),
        ];
        let active = second.workdir().to_path_buf();
        cx.update(|cx| {
            init_test_app(config_dir.path(), cx);
            let profile_id = AppServices::global(cx).active_profile().id.clone();
            AppServices::update_state(cx, |state| {
                state.open_tabs.insert(
                    profile_id,
                    OpenTabs {
                        repositories: tabs,
                        active: Some(active),
                    },
                );
            });
        });

        let (handle, workspace) = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| Workspace::new(None, Vec::new(), window, cx))
            })
            .unwrap()
        });
        cx.wait_for(handle, Duration::from_secs(30), |_, cx| {
            workspace.read(cx).tab_count() == 2
                && active_workdir(&workspace, cx).as_deref() == Some(second.workdir())
        })
        .await;
    }

    #[gpui_kit::test]
    async fn restored_tabs_load_the_shown_one_first(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let config_dir = tempfile::tempdir().unwrap();
        let repos: Vec<TestRepo> = (0..4)
            .map(|ix| {
                let repo = TestRepo::new().unwrap();
                repo.write("a.txt", &format!("{ix}\n")).unwrap();
                repo.commit_all("Initial").unwrap();
                repo
            })
            .collect();
        let tabs: Vec<std::path::PathBuf> = repos
            .iter()
            .map(|repo| repo.workdir().to_path_buf())
            .collect();
        let shown = 2;
        let active = tabs[shown].clone();
        cx.update(|cx| {
            init_test_app(config_dir.path(), cx);
            let profile_id = AppServices::global(cx).active_profile().id.clone();
            AppServices::update_state(cx, |state| {
                state.open_tabs.insert(
                    profile_id,
                    OpenTabs {
                        repositories: tabs.clone(),
                        active: Some(active),
                    },
                );
            });
        });

        let (handle, workspace) = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| Workspace::new(None, Vec::new(), window, cx))
            })
            .unwrap()
        });
        // Hidden tabs wait for the shown tab's history, then load one at a
        // time without watching.
        cx.wait_for(handle, Duration::from_secs(30), |_, cx| {
            let repositories = workspace.read(cx).tab_repositories();
            if repositories.len() < tabs.len() {
                return false;
            }
            let shown_loaded = repositories[shown].read(cx).is_loaded();
            let hidden: Vec<&crate::repository::Repository> = repositories
                .iter()
                .enumerate()
                .filter(|(ix, _)| *ix != shown)
                .map(|(_, repository)| repository.read(cx))
                .collect();
            assert!(shown_loaded || hidden.iter().all(|hidden| !hidden.load_started()));
            assert!(hidden.iter().filter(|hidden| hidden.is_loading()).count() <= 1);
            assert!(hidden.iter().all(|hidden| !hidden.is_watching()));
            assert!(repositories[shown].read(cx).is_watching());
            hidden.iter().all(|hidden| hidden.is_loaded())
        })
        .await;
        cx.update_window(handle, |_, window, _| {
            for tab in &tabs {
                window.find(keyed_id("tab", tab.display().to_string()));
            }
        })
        .unwrap();

        // Showing a tab watches it; the tab it replaces stops.
        cx.update_window(handle, |_, window, cx| {
            window.dispatch_action(Box::new(crate::NextTab), cx)
        })
        .unwrap();
        cx.wait_for(handle, Duration::from_secs(30), |_, cx| {
            let repositories = workspace.read(cx).tab_repositories();
            repositories[shown + 1].read(cx).is_watching()
                && !repositories[shown].read(cx).is_watching()
        })
        .await;
    }

    #[gpui_kit::test]
    async fn tab_clicks_switch_tabs_and_close_without_switching(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let config_dir = tempfile::tempdir().unwrap();
        cx.update(|cx| init_test_app(config_dir.path(), cx));
        let repos: Vec<TestRepo> = (0..3)
            .map(|ix| {
                let repo = TestRepo::new().unwrap();
                repo.write("a.txt", &format!("{ix}\n")).unwrap();
                repo.commit_all("Initial").unwrap();
                repo
            })
            .collect();
        let [first, second, third] = &repos[..] else {
            unreachable!()
        };
        let key = |repo: &TestRepo| repo.workdir().display().to_string();

        let (handle, workspace) = open_workspace(first, cx);
        let timeout = Duration::from_secs(30);
        let paths = vec![
            (second.workdir().to_path_buf(), RepositorySource::Recent),
            (third.workdir().to_path_buf(), RepositorySource::Recent),
        ];
        cx.update_window(handle, |_, window, cx| {
            workspace.update(cx, |workspace, cx| {
                workspace.open_paths(paths, Some(1), window, cx)
            })
        })
        .unwrap();
        cx.wait_for(handle, timeout, |window, cx| {
            active_workdir(&workspace, cx).as_deref() == Some(third.workdir())
                && window.try_find(keyed_id("tab", key(first))).is_some()
        })
        .await;

        // Closing a tab in the background keeps the shown one.
        cx.update_window(handle, |_, window, cx| {
            window.click(keyed_id("tab-close", key(first)), cx)
        })
        .unwrap();
        cx.wait_for(handle, timeout, |_, cx| workspace.read(cx).tab_count() == 2)
            .await;
        cx.update(|cx| {
            assert_eq!(
                active_workdir(&workspace, cx).as_deref(),
                Some(third.workdir())
            )
        });

        // Pressing a tab shows it before the button is released.
        cx.update_window(handle, |_, window, cx| {
            let position = window.find(keyed_id("tab", key(second))).bounds().center();
            window.dispatch_event(
                PlatformInput::MouseDown(MouseDownEvent {
                    button: MouseButton::Left,
                    position,
                    modifiers: Modifiers::default(),
                    click_count: 1,
                    first_mouse: false,
                }),
                cx,
            );
        })
        .unwrap();
        cx.update(|cx| {
            assert_eq!(
                active_workdir(&workspace, cx).as_deref(),
                Some(second.workdir())
            )
        });
    }
}
