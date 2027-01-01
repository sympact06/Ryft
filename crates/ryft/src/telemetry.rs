//! Anonymous usage telemetry: records typed events from `ryft_telemetry`'s
//! catalog into a local queue and sends it to the Ryft website every ten
//! minutes, once the user has seen that Ryft does this.
//!
//! Nothing is recorded while the `telemetry` setting is off, when
//! `DO_NOT_TRACK` or `RYFT_TELEMETRY=0` is set, or in a debug build without
//! `RYFT_TELEMETRY=1`. Tests start telemetry themselves with `start`.

use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, Once, OnceLock},
    time::{Duration, Instant},
};

use chrono::Utc;
use gpui_kit::component::{
    Sizable as _, WindowExt as _, button::Button, notification::Notification,
};
use gpui_kit::{App, AppContext as _, Global, Subscription, Task};
use ryft_config::{
    Appearance, DiffInlineHighlight, DiffLayout, HashAlgorithm, PullMode, Settings, SigningFormat,
    TokenSource,
};
use ryft_git::{
    ConflictSide, GitError, Operation, PatchKind, PullStrategy, RebaseAction, ResetMode,
    SequenceKind,
};
use ryft_telemetry::{
    Context, Event, InstallKind, MajorMinor, Name, Queue, QueuedEvent, Semver, Timestamp, counters,
    event::{
        ActionName, ActionSource, Bucket, DefaultBranch, ErrorArea, Launch, OperationFinished,
        Outcome, RebaseTodo, SettingValue, SettingsSnapshot, SignInMethod, TerminalApp, Thread,
        Trigger, View,
    },
    panic::{
        PendingPanic, SessionMarker, remove_session_marker, sanitize_location, take_pending_panic,
        take_session_marker, write_pending_panic, write_session_marker,
    },
    transport::{self, SENT_DIRECTORY},
};

use crate::{ResultExt as _, workspace::AppServices};

/// When the process started, set first thing in `main_entry`.
pub static PROCESS_START: OnceLock<Instant> = OnceLock::new();

const DIRECTORY: &str = "telemetry";
const SNAPSHOT_DAY_FILE: &str = "snapshot-day";
const FIRST_TICK: Duration = Duration::from_secs(60);
const TICK: Duration = Duration::from_secs(10 * 60);
const FIRST_BACKOFF: Duration = Duration::from_secs(60);
const MAX_BACKOFF: Duration = Duration::from_secs(6 * 60 * 60);
/// Diff load times kept for the session's percentiles.
const MAX_SESSION_DIFF_LOADS: usize = 10_000;

/// Why telemetry is off regardless of the setting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Blocker {
    DoNotTrack,
    EnvironmentVariable,
    DevelopmentBuild,
}

impl Blocker {
    /// From the environment, by the rules in the module comment.
    pub fn from_environment(
        do_not_track: Option<&str>,
        ryft_telemetry: Option<&str>,
        debug_build: bool,
    ) -> Option<Blocker> {
        let set = |value: Option<&str>| value.is_some_and(|value| !value.trim().is_empty());
        let off = |value: Option<&str>| {
            value.is_some_and(|value| {
                matches!(
                    value.trim().to_ascii_lowercase().as_str(),
                    "0" | "false" | "off" | "no"
                )
            })
        };
        if set(do_not_track) && !off(do_not_track) {
            Some(Blocker::DoNotTrack)
        } else if off(ryft_telemetry) {
            Some(Blocker::EnvironmentVariable)
        } else if debug_build && ryft_telemetry.map(str::trim) != Some("1") {
            Some(Blocker::DevelopmentBuild)
        } else {
            None
        }
    }

    pub fn explanation(self) -> &'static str {
        match self {
            Blocker::DoNotTrack => "Off because DO_NOT_TRACK is set.",
            Blocker::EnvironmentVariable => "Off because RYFT_TELEMETRY=0 is set.",
            Blocker::DevelopmentBuild => {
                "Off in development builds. Set RYFT_TELEMETRY=1 to try it."
            }
        }
    }
}

/// Set when the environment turned telemetry off.
struct Blocked(Blocker);

impl Global for Blocked {}

pub struct Options {
    /// `<config>/telemetry`.
    pub directory: PathBuf,
    pub endpoint: String,
    pub install_kind: InstallKind,
}

/// The queue and whether writing to disk is still allowed: turning
/// telemetry off flips it under the same lock a background flush takes, so
/// no flush writes the folder again after it was wiped.
struct Shared {
    queue: Queue,
    active: bool,
}

#[derive(Default)]
struct SessionTotals {
    repositories_shown: u32,
    commits_selected: u32,
    diffs_opened: u32,
    diff_loads_ms: Vec<u64>,
    languages: BTreeMap<Name, u32>,
}

pub struct Telemetry {
    directory: PathBuf,
    endpoint: String,
    session_id: String,
    context: Context,
    seq: u64,
    shared: Arc<Mutex<Shared>>,
    started: Instant,
    started_at: Timestamp,
    foreground_since: Option<Instant>,
    foreground_total: Duration,
    foreground_window: Duration,
    backoff: Option<Duration>,
    retry_at: Option<Instant>,
    flushing: bool,
    snapshot_pending: bool,
    totals: SessionTotals,
    _timer: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl Global for Telemetry {}

fn lock(shared: &Mutex<Shared>) -> MutexGuard<'_, Shared> {
    shared
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub fn directory(cx: &App) -> PathBuf {
    AppServices::global(cx).config.directory().join(DIRECTORY)
}

/// Starts telemetry for the running app, unless the environment turns it
/// off. Call after `updater::init`.
pub fn init(cx: &mut App) {
    let environment = |name: &str| std::env::var(name).ok();
    if let Some(blocker) = Blocker::from_environment(
        environment("DO_NOT_TRACK").as_deref(),
        environment("RYFT_TELEMETRY").as_deref(),
        cfg!(debug_assertions),
    ) {
        cx.set_global(Blocked(blocker));
        return;
    }
    let endpoint = environment("RYFT_TELEMETRY_URL")
        .filter(|url| !url.trim().is_empty())
        .unwrap_or_else(|| ryft_telemetry::DEFAULT_ENDPOINT.to_string());
    let install_kind = if cfg!(debug_assertions) {
        InstallKind::Development
    } else if crate::updater::is_mac_bundle() {
        InstallKind::MacBundle
    } else {
        InstallKind::Standalone
    };
    let options = Options {
        directory: directory(cx),
        endpoint,
        install_kind,
    };
    start(options, cx);
    install_panic_hook();
}

/// Loads the queue, reports how the previous session ended and starts the
/// timer. `init` calls this for the app; tests call it with a mock endpoint.
pub fn start(options: Options, cx: &mut App) {
    let Options {
        directory,
        endpoint,
        install_kind,
    } = options;
    let mut queue = Queue::load(&directory);
    let context = Context::detect(current_version(), install_kind);
    let session_id = uuid::Uuid::new_v4().to_string();
    let recording = AppServices::global(cx).settings.telemetry;
    let previous = take_session_marker(&directory);
    let panic = take_pending_panic(&directory);
    if recording {
        let mut seq = 0;
        let mut push = |session_id: String, context: Context, at: Timestamp, event: Event| {
            seq += 1;
            queue.push(QueuedEvent {
                session_id,
                context,
                seq,
                at,
                event,
                batch_id: None,
            });
        };
        match (panic, previous) {
            (Some(panic), previous) => {
                let context = previous
                    .filter(|previous| previous.session_id == panic.session_id)
                    .map_or_else(|| context.clone(), |previous| previous.context);
                push(
                    panic.session_id,
                    context,
                    panic.at,
                    Event::Panic {
                        location: panic.location,
                        thread: panic.thread,
                    },
                );
            }
            (None, Some(previous)) => push(
                previous.session_id,
                previous.context,
                Timestamp::now(),
                Event::UncleanExit {},
            ),
            (None, None) => {}
        }
    }
    let shared = Arc::new(Mutex::new(Shared {
        queue,
        active: recording,
    }));
    let timer = cx.spawn(async move |cx| {
        cx.background_executor().timer(FIRST_TICK).await;
        loop {
            if let Some(flush) = cx.update(tick) {
                flush.await;
            }
            cx.background_executor().timer(TICK).await;
        }
    });
    let subscriptions = vec![
        cx.observe_keystrokes(|event, _, cx| {
            if let Some(action) = event
                .action
                .as_ref()
                .and_then(|action| ActionName::new(action.name()))
            {
                record(
                    cx,
                    Event::ActionInvoked {
                        action,
                        source: ActionSource::Keyboard,
                    },
                );
            }
        }),
        cx.on_app_quit(|cx| {
            end_session(cx);
            async {}
        }),
    ];
    let now = Instant::now();
    cx.set_global(Telemetry {
        directory,
        endpoint,
        session_id,
        context,
        seq: 0,
        shared,
        started: PROCESS_START.get().copied().unwrap_or(now),
        started_at: Timestamp::now(),
        foreground_since: None,
        foreground_total: Duration::ZERO,
        foreground_window: Duration::ZERO,
        backoff: None,
        retry_at: None,
        flushing: false,
        snapshot_pending: true,
        totals: SessionTotals::default(),
        _timer: timer,
        _subscriptions: subscriptions,
    });
    if recording {
        begin_recording(cx);
    }
}

fn current_version() -> Semver {
    Semver::parse(env!("CARGO_PKG_VERSION")).unwrap_or(Semver::new(0, 0, 0))
}

/// Gives the installation an id and marks the session as running.
fn begin_recording(cx: &mut App) {
    if AppServices::global(cx).state.telemetry_id.is_none() {
        AppServices::update_state(cx, |state| {
            state.telemetry_id = Some(uuid::Uuid::new_v4().to_string());
        });
    }
    counters::set_enabled(true);
    let telemetry = cx.global_mut::<Telemetry>();
    lock(&telemetry.shared).active = true;
    let marker = SessionMarker {
        session_id: telemetry.session_id.clone(),
        context: telemetry.context.clone(),
        started_at: telemetry.started_at,
    };
    write_session_marker(&telemetry.directory, &marker).log_err();
    *panic_target() = Some((telemetry.directory.clone(), telemetry.session_id.clone()));
}

/// Whether events are being recorded now.
pub fn is_recording(cx: &App) -> bool {
    cx.has_global::<Telemetry>()
        && cx.try_global::<AppServices>().is_some_and(|services| {
            services.settings.telemetry && services.state.telemetry_id.is_some()
        })
}

/// What turned telemetry off from the environment, if anything.
pub fn blocker(cx: &App) -> Option<Blocker> {
    cx.try_global::<Blocked>().map(|blocked| blocked.0)
}

/// What the Privacy switches say Ryft shares.
pub const SUMMARY: &str = "Usage counts, performance and crashes. Never paths, names or code.";

/// The Privacy switch's subtitle, which names the environment variable
/// when one turned telemetry off.
pub fn switch_description(cx: &App) -> &'static str {
    blocker(cx).map_or(SUMMARY, Blocker::explanation)
}

/// Adds `event` to the queue; does nothing while telemetry is off.
pub fn record(cx: &mut App, event: Event) {
    if !is_recording(cx) {
        return;
    }
    let telemetry = cx.global_mut::<Telemetry>();
    telemetry.seq += 1;
    let queued = QueuedEvent {
        session_id: telemetry.session_id.clone(),
        context: telemetry.context.clone(),
        seq: telemetry.seq,
        at: Timestamp::now(),
        event,
        batch_id: None,
    };
    let mut shared = lock(&telemetry.shared);
    if shared.active {
        shared.queue.push(queued);
    }
}

pub fn view_opened(view: View, cx: &mut App) {
    record(cx, Event::ViewOpened { view });
}

/// Tells users who finished the setup assistant before telemetry existed,
/// or skipped past its last step, that Ryft shares usage data, once. Does
/// nothing after the assistant's Start step was finished, which showed it.
pub fn show_notice(cx: &mut App) {
    let services = AppServices::global(cx);
    if !services.state.onboarding_completed
        || services.state.telemetry_notice_seen
        || !cx.has_global::<Telemetry>()
    {
        return;
    }
    let Some(handle) = services.main_window else {
        return;
    };
    let notification = Notification::info(
        "Ryft now shares anonymous usage data, such as which features are used, how long \
         things take and where it crashes. It never sends paths, names or code. You can turn \
         this off in Settings → General, which also links to what Ryft collects.",
    )
    .title("Anonymous usage data")
    .autohide(false)
    .action(|_, _, cx| {
        Button::new("notification-telemetry-settings")
            .small()
            .outline()
            .label("Open Settings")
            .on_click(cx.listener(|notification, _, window, cx| {
                crate::settings_window::open_settings(
                    crate::settings_window::SettingsPage::General,
                    cx,
                );
                notification.dismiss(window, cx);
            }))
    });
    handle
        .update(cx, |_, window, cx| {
            window.push_notification(notification, cx)
        })
        .log_err();
    mark_notice_seen(cx);
}

pub fn error_shown(area: ErrorArea, error_kind: Option<&'static str>, cx: &mut App) {
    record(
        cx,
        Event::ErrorShown {
            area,
            error_kind: error_kind.map(Name::new),
        },
    );
}

/// Marks that the user has seen that Ryft shares usage data, which lets
/// the queue be sent.
pub fn mark_notice_seen(cx: &mut App) {
    if !AppServices::global(cx).state.telemetry_notice_seen {
        AppServices::update_state(cx, |state| state.telemetry_notice_seen = true);
    }
}

/// Tracks how long the main window is in front, for heartbeats.
pub fn window_activated(active: bool, cx: &mut App) {
    if !cx.has_global::<Telemetry>() {
        return;
    }
    let telemetry = cx.global_mut::<Telemetry>();
    let now = Instant::now();
    match (active, telemetry.foreground_since) {
        (true, None) => telemetry.foreground_since = Some(now),
        (false, Some(since)) => {
            let elapsed = now - since;
            telemetry.foreground_window += elapsed;
            telemetry.foreground_total += elapsed;
            telemetry.foreground_since = None;
        }
        _ => {}
    }
}

/// Records `app_started` once the main window is open; reads the version
/// What's New last showed, so call it before `whats_new::show_after_update`.
pub fn app_started(cx: &mut App) {
    let Some(telemetry) = cx.try_global::<Telemetry>() else {
        return;
    };
    let startup_ms = duration_ms(telemetry.started.elapsed());
    let services = AppServices::global(cx);
    let state = &services.state;
    let previous_version = state.last_seen_version.as_deref().and_then(Semver::parse);
    let current = current_version();
    let launch = match previous_version {
        None if !state.onboarding_completed => Launch::FirstRun,
        Some(previous) if previous != current => Launch::AfterUpdate,
        _ => Launch::Normal,
    };
    let restored_tabs = state
        .open_tabs
        .get(&services.active_profile().id)
        .map_or(0, |tabs| tabs.repositories.len());
    record(
        cx,
        Event::AppStarted {
            launch,
            startup_ms,
            restored_tabs: Bucket::from_len(restored_tabs),
            previous_version: previous_version.filter(|_| launch == Launch::AfterUpdate),
        },
    );
}

/// Adds git's version to the session's context and records the day's
/// settings snapshot, which needs to know whether Git LFS is installed.
pub fn git_detected(version: Option<&str>, cx: &mut App) {
    if !cx.has_global::<Telemetry>() {
        return;
    }
    let telemetry = cx.global_mut::<Telemetry>();
    telemetry.context.git_version = version.and_then(MajorMinor::parse);
    if !telemetry.snapshot_pending || !is_recording(cx) {
        return;
    }
    let telemetry = cx.global_mut::<Telemetry>();
    telemetry.snapshot_pending = false;
    let day_file = telemetry.directory.join(SNAPSHOT_DAY_FILE);
    let today = Utc::now().date_naive().to_string();
    if fs::read_to_string(&day_file).is_ok_and(|day| day.trim() == today) {
        return;
    }
    let display_scale = AppServices::global(cx)
        .main_window
        .and_then(|window| window.update(cx, |_, window, _| window.scale_factor()).ok())
        .unwrap_or(1.0);
    let snapshot = settings_snapshot(display_scale, cx);
    record(cx, Event::SettingsSnapshot(Box::new(snapshot)));
    ryft_telemetry::write_atomically(&day_file, today.as_bytes()).log_err();
}

fn settings_snapshot(display_scale: f32, cx: &App) -> SettingsSnapshot {
    let services = AppServices::global(cx);
    let settings = &services.settings;
    let profiles = &services.profiles.profiles;
    let count = |filter: &dyn Fn(&ryft_config::Profile) -> bool| {
        u32::try_from(profiles.iter().filter(|profile| filter(profile)).count()).unwrap_or(u32::MAX)
    };
    let signing = |format: SigningFormat| {
        move |profile: &ryft_config::Profile| {
            profile
                .signing
                .as_ref()
                .is_some_and(|signing| signing.format == format && signing.has_key())
        }
    };
    let mut github_methods: Vec<SignInMethod> = profiles
        .iter()
        .filter_map(|profile| profile.github.as_ref())
        .map(|account| match account.token_source {
            TokenSource::GithubCli => SignInMethod::GhCli,
            // Profiles don't remember whether a keychain token came from
            // the device flow or was pasted; the device flow is the default.
            TokenSource::Keychain => SignInMethod::DeviceFlow,
        })
        .collect();
    github_methods.sort();
    github_methods.dedup();
    SettingsSnapshot {
        appearance: Name::new(appearance_name(settings.appearance)),
        ui_font_size: settings.ui_font_size,
        diff_layout: Name::new(diff_layout_name(settings.diff_layout)),
        diff_wrap: settings.diff_wrap,
        diff_ignore_whitespace: settings.diff_ignore_whitespace,
        diff_inline_highlight: Name::new(inline_highlight_name(settings.diff_inline_highlight)),
        show_remote_branches: settings.show_remote_branches,
        fetch_on_open: settings.fetch_on_open,
        auto_fetch_minutes: settings.auto_fetch_minutes,
        pull_mode: Name::new(pull_mode_name(settings.pull_mode)),
        default_branch_name: DefaultBranch::from_setting(&settings.default_branch_name),
        check_for_updates: settings.check_for_updates,
        custom_git_executable: settings.git_executable.is_some(),
        terminal_app: TerminalApp::from_setting(settings.terminal_app.as_deref()),
        profiles: Bucket::from_len(profiles.len()),
        profiles_signing_ssh: count(&signing(SigningFormat::Ssh)),
        profiles_signing_openpgp: count(&signing(SigningFormat::OpenPgp)),
        profiles_with_ssh_key: count(&|profile| profile.ssh_key_path.is_some()),
        github_accounts: count(&|profile| profile.github.is_some()),
        github_methods,
        open_tabs: Bucket::from_len(
            services
                .state
                .open_tabs
                .get(&services.active_profile().id)
                .map_or(0, |tabs| tabs.repositories.len()),
        ),
        recent_repositories: Bucket::from_len(
            services
                .state
                .recent_for(&services.active_profile().id)
                .len(),
        ),
        displays: u32::try_from(cx.displays().len()).unwrap_or(u32::MAX),
        display_scale,
        git_lfs: services.git_lfs.is_some(),
    }
}

fn appearance_name(appearance: Appearance) -> &'static str {
    match appearance {
        Appearance::Dark => "dark",
        Appearance::Light => "light",
        Appearance::System => "system",
    }
}

fn diff_layout_name(layout: DiffLayout) -> &'static str {
    match layout {
        DiffLayout::Unified => "unified",
        DiffLayout::Split => "split",
    }
}

fn inline_highlight_name(highlight: DiffInlineHighlight) -> &'static str {
    match highlight {
        DiffInlineHighlight::Words => "words",
        DiffInlineHighlight::Characters => "characters",
        DiffInlineHighlight::Off => "off",
    }
}

fn pull_mode_name(mode: PullMode) -> &'static str {
    match mode {
        PullMode::FastForwardIfPossible => "fast_forward_if_possible",
        PullMode::FastForwardOnly => "fast_forward_only",
        PullMode::Rebase => "rebase",
    }
}

/// Records `setting_changed` for every setting that differs, and turns
/// telemetry on or off with its own setting. Destructuring without `..`
/// makes a new setting fail to compile until it is handled here.
pub fn settings_changed(old: &Settings, new: &Settings, cx: &mut App) {
    let Settings {
        version: _,
        appearance,
        ui_font_size,
        diff_layout,
        diff_wrap,
        diff_ignore_whitespace,
        diff_inline_highlight,
        show_remote_branches,
        fetch_on_open,
        auto_fetch_minutes,
        pull_mode,
        default_branch_name,
        new_repository_hash,
        check_for_updates,
        git_executable,
        terminal_app,
        telemetry,
        chatgpt_host_id: _,
        allow_agents: _,
        auto_allow_agents: _,
        ask_terminal_commands: _,
    } = new;
    if old.telemetry && !telemetry {
        // The change itself isn't recorded: it would only be wiped.
        disable(cx);
        return;
    }
    if !old.telemetry && *telemetry {
        enable(cx);
    }
    let mut changes: Vec<(&'static str, SettingValue)> = Vec::new();
    let name = |name: &'static str| SettingValue::Name(Name::new(name));
    if old.appearance != *appearance {
        changes.push(("appearance", name(appearance_name(*appearance))));
    }
    if old.ui_font_size != *ui_font_size {
        changes.push((
            "ui_font_size",
            SettingValue::Number(f64::from(*ui_font_size)),
        ));
    }
    if old.diff_layout != *diff_layout {
        changes.push(("diff_layout", name(diff_layout_name(*diff_layout))));
    }
    if old.diff_wrap != *diff_wrap {
        changes.push(("diff_wrap", SettingValue::Bool(*diff_wrap)));
    }
    if old.diff_ignore_whitespace != *diff_ignore_whitespace {
        changes.push((
            "diff_ignore_whitespace",
            SettingValue::Bool(*diff_ignore_whitespace),
        ));
    }
    if old.diff_inline_highlight != *diff_inline_highlight {
        changes.push((
            "diff_inline_highlight",
            name(inline_highlight_name(*diff_inline_highlight)),
        ));
    }
    if old.show_remote_branches != *show_remote_branches {
        changes.push((
            "show_remote_branches",
            SettingValue::Bool(*show_remote_branches),
        ));
    }
    if old.fetch_on_open != *fetch_on_open {
        changes.push(("fetch_on_open", SettingValue::Bool(*fetch_on_open)));
    }
    if old.auto_fetch_minutes != *auto_fetch_minutes {
        changes.push((
            "auto_fetch_minutes",
            SettingValue::Number(f64::from(*auto_fetch_minutes)),
        ));
    }
    if old.pull_mode != *pull_mode {
        changes.push(("pull_mode", name(pull_mode_name(*pull_mode))));
    }
    if old.default_branch_name != *default_branch_name {
        changes.push((
            "default_branch_name",
            name(DefaultBranch::from_setting(default_branch_name).name()),
        ));
    }
    if old.new_repository_hash != *new_repository_hash {
        let value = match new_repository_hash {
            HashAlgorithm::Sha1 => "sha1",
            HashAlgorithm::Sha256 => "sha256",
        };
        changes.push(("new_repository_hash", name(value)));
    }
    if old.check_for_updates != *check_for_updates {
        changes.push(("check_for_updates", SettingValue::Bool(*check_for_updates)));
    }
    if old.git_executable != *git_executable {
        let value = if git_executable.is_some() {
            "custom"
        } else {
            "default"
        };
        changes.push(("git_executable", name(value)));
    }
    if old.terminal_app != *terminal_app {
        changes.push((
            "terminal_app",
            name(TerminalApp::from_setting(terminal_app.as_deref()).name()),
        ));
    }
    if old.telemetry != *telemetry {
        changes.push(("telemetry", SettingValue::Bool(*telemetry)));
    }
    for (setting, value) in changes {
        record(
            cx,
            Event::SettingChanged {
                setting: Name::new(setting),
                value,
            },
        );
    }
}

/// Turns recording on with a new installation id.
fn enable(cx: &mut App) {
    if !cx.has_global::<Telemetry>() {
        return;
    }
    AppServices::update_state(cx, |state| state.telemetry_id = None);
    begin_recording(cx);
}

/// Stops recording and wipes everything telemetry kept: the queue, the
/// `telemetry` folder and the installation id. What the website already
/// received stays until it expires there.
fn disable(cx: &mut App) {
    counters::set_enabled(false);
    *panic_target() = None;
    let directory = cx
        .try_global::<Telemetry>()
        .map_or_else(|| directory(cx), |telemetry| telemetry.directory.clone());
    if let Some(telemetry) = cx.try_global::<Telemetry>() {
        let mut shared = lock(&telemetry.shared);
        shared.active = false;
        shared.queue.clear();
        remove_directory(&directory).log_err();
    } else {
        remove_directory(&directory).log_err();
    }
    if cx.has_global::<Telemetry>() {
        let telemetry = cx.global_mut::<Telemetry>();
        telemetry.totals = SessionTotals::default();
        telemetry.backoff = None;
        telemetry.retry_at = None;
    }
    if AppServices::global(cx).state.telemetry_id.is_some() {
        AppServices::update_state(cx, |state| state.telemetry_id = None);
    }
}

fn remove_directory(directory: &Path) -> io::Result<()> {
    match fs::remove_dir_all(directory) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Opens the folder of batches sent in the last seven days.
pub fn show_sent_data(cx: &mut App) {
    let sent = directory(cx).join(SENT_DIRECTORY);
    fs::create_dir_all(&sent).log_err();
    cx.reveal_path(&sent);
}

/// One timer step: a heartbeat when the window was in front, the drained
/// counters, a save, and a flush once the notice was seen. Returns the
/// flush, if one started.
pub fn tick(cx: &mut App) -> Option<Task<()>> {
    if !is_recording(cx) {
        return None;
    }
    let telemetry = cx.global_mut::<Telemetry>();
    let now = Instant::now();
    if let Some(since) = telemetry.foreground_since {
        telemetry.foreground_window += now - since;
        telemetry.foreground_total += now - since;
        telemetry.foreground_since = Some(now);
    }
    let foreground = std::mem::take(&mut telemetry.foreground_window);
    if !foreground.is_zero() {
        let foreground_s = u32::try_from(foreground.as_secs().min(600)).unwrap_or(600);
        record(cx, Event::Heartbeat { foreground_s });
    }
    drain_counters(cx);
    save_queue(cx);
    flush(cx)
}

/// Moves the counters into the session totals and records the logged
/// errors of this window.
fn drain_counters(cx: &mut App) {
    let drained = counters::drain();
    for event in drained.error_events() {
        record(cx, event);
    }
    let telemetry = cx.global_mut::<Telemetry>();
    let totals = &mut telemetry.totals;
    totals.repositories_shown = totals
        .repositories_shown
        .saturating_add(drained.repositories_shown);
    totals.commits_selected = totals
        .commits_selected
        .saturating_add(drained.commits_selected);
    totals.diffs_opened = totals.diffs_opened.saturating_add(drained.diffs_opened);
    let room = MAX_SESSION_DIFF_LOADS.saturating_sub(totals.diff_loads_ms.len());
    totals
        .diff_loads_ms
        .extend(drained.diff_loads_ms.into_iter().take(room));
    for (language, count) in drained.languages {
        *totals.languages.entry(language).or_insert(0) += count;
    }
}

fn save_queue(cx: &App) {
    let telemetry = cx.global::<Telemetry>();
    let shared = lock(&telemetry.shared);
    if shared.active {
        shared.queue.save().log_err();
    }
}

/// Sends the queue in the background, unless the notice wasn't seen yet,
/// a flush is running or a failed one is waiting out its backoff.
fn flush(cx: &mut App) -> Option<Task<()>> {
    let services = AppServices::global(cx);
    let install_id = services.state.telemetry_id.clone()?;
    if !services.state.telemetry_notice_seen {
        return None;
    }
    let telemetry = cx.global_mut::<Telemetry>();
    if telemetry.flushing
        || telemetry
            .retry_at
            .is_some_and(|retry_at| Instant::now() < retry_at)
    {
        return None;
    }
    telemetry.flushing = true;
    let shared = telemetry.shared.clone();
    let endpoint = telemetry.endpoint.clone();
    let directory = telemetry.directory.clone();
    let task =
        cx.background_spawn(async move { send_queue(&shared, &endpoint, &directory, &install_id) });
    Some(cx.spawn(async move |cx| {
        let retry = task.await;
        cx.update(|cx| {
            if !cx.has_global::<Telemetry>() {
                return;
            }
            let telemetry = cx.global_mut::<Telemetry>();
            telemetry.flushing = false;
            if retry {
                let backoff = telemetry
                    .backoff
                    .map_or(FIRST_BACKOFF, |backoff| (backoff * 2).min(MAX_BACKOFF));
                telemetry.backoff = Some(backoff);
                telemetry.retry_at = Some(Instant::now() + backoff);
            } else {
                telemetry.backoff = None;
                telemetry.retry_at = None;
            }
        });
    }))
}

/// Sends every batch; returns whether one has to be retried later.
fn send_queue(shared: &Mutex<Shared>, endpoint: &str, directory: &Path, install_id: &str) -> bool {
    let now = Utc::now();
    let batches = {
        let mut shared = lock(shared);
        if !shared.active {
            return false;
        }
        shared.queue.prune(now);
        let batches = transport::build_batches(&mut shared.queue, install_id, now);
        shared.queue.save().log_err();
        batches
    };
    for batch in batches {
        let body = match batch.to_json() {
            Ok(body) => body,
            Err(error) => {
                tracing::warn!("couldn't serialize a telemetry batch: {error}");
                let mut shared = lock(shared);
                shared.queue.remove_batch(&batch.batch_id);
                continue;
            }
        };
        let outcome = transport::send(endpoint, &body);
        let mut shared = lock(shared);
        if !shared.active {
            return false;
        }
        match outcome {
            ryft_telemetry::Outcome::Sent => {
                transport::record_sent(directory, &body, now).log_err();
                shared.queue.remove_batch(&batch.batch_id);
            }
            ryft_telemetry::Outcome::Rejected => {
                tracing::warn!("the website refused a telemetry batch");
                shared.queue.remove_batch(&batch.batch_id);
            }
            ryft_telemetry::Outcome::Retry => return true,
        }
        shared.queue.save().log_err();
    }
    false
}

/// Records `session_ended`, saves the queue and removes the session marker.
/// Runs at quit and sends nothing.
fn end_session(cx: &mut App) {
    if !is_recording(cx) {
        return;
    }
    window_activated(false, cx);
    drain_counters(cx);
    let telemetry = cx.global_mut::<Telemetry>();
    let totals = std::mem::take(&mut telemetry.totals);
    let mut languages: Vec<(Name, u32)> = totals.languages.into_iter().collect();
    languages.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
    languages.truncate(ryft_telemetry::event::MAX_LANGUAGES);
    let event = Event::SessionEnded {
        duration_s: telemetry.started.elapsed().as_secs(),
        foreground_s: telemetry.foreground_total.as_secs(),
        repositories_shown: totals.repositories_shown,
        commits_selected: totals.commits_selected,
        diffs_opened: totals.diffs_opened,
        diff_load_p50_ms: counters::percentile(&totals.diff_loads_ms, 50),
        diff_load_p95_ms: counters::percentile(&totals.diff_loads_ms, 95),
        languages: languages.into_iter().collect(),
    };
    record(cx, event);
    save_queue(cx);
    let telemetry = cx.global::<Telemetry>();
    remove_session_marker(&telemetry.directory).log_err();
}

/// Builds `operation_finished` for an operation that ran for `duration`.
pub fn operation_finished(
    operation: &Operation,
    interactive: bool,
    outcome: Outcome,
    error: Option<&GitError>,
    duration: Duration,
    cx: &mut App,
) {
    if !is_recording(cx) {
        return;
    }
    let files = match operation {
        Operation::Stage(paths) | Operation::Unstage(paths) | Operation::MarkResolved(paths) => {
            paths.len()
        }
        Operation::Discard { tracked, untracked } => tracked.len() + untracked.len(),
        Operation::SubmoduleUpdate { paths } => paths.len(),
        Operation::TakeSide { .. }
        | Operation::ApplyPatch { .. }
        | Operation::IgnorePath { .. } => 1,
        _ => 0,
    };
    let mut event = OperationFinished::new(
        Name::new(operation.telemetry_kind()),
        if interactive {
            Trigger::User
        } else {
            Trigger::Automatic
        },
        outcome,
        error.map(|error| Name::new(error.telemetry_kind())),
        duration_ms(duration),
        Bucket::from_len(files),
    );
    let profile = AppServices::global(cx).active_profile();
    let signs = |commits: bool| {
        profile.signing.as_ref().is_some_and(|signing| {
            signing.has_key()
                && if commits {
                    signing.sign_commits
                } else {
                    signing.sign_tags
                }
        })
    };
    match operation {
        Operation::Commit { amend, .. } => {
            event.amend = Some(*amend);
            event.signed = Some(signs(true));
        }
        Operation::CreateTag { sign, message, .. } => {
            event.signed = Some(*sign && message.is_some());
        }
        Operation::Pull(strategy) => {
            event.pull_strategy = Some(Name::new(match strategy {
                PullStrategy::FastForwardIfPossible => "fast_forward_if_possible",
                PullStrategy::FastForwardOnly => "fast_forward_only",
                PullStrategy::Rebase => "rebase",
            }));
        }
        Operation::Push { set_upstream, .. } => event.set_upstream = Some(*set_upstream),
        Operation::StashPush {
            include_untracked, ..
        } => event.include_untracked = Some(*include_untracked),
        Operation::Reset { mode, .. } => {
            event.reset_mode = Some(Name::new(match mode {
                ResetMode::Soft => "soft",
                ResetMode::Mixed => "mixed",
                ResetMode::Hard => "hard",
            }));
        }
        Operation::ApplyPatch { kind, .. } => {
            event.patch_kind = Some(Name::new(match kind {
                PatchKind::Stage => "stage",
                PatchKind::Unstage => "unstage",
                PatchKind::Discard => "discard",
            }));
        }
        Operation::Continue(sequence, _) | Operation::Abort(sequence) => {
            event.sequence = Some(Name::new(sequence_name(*sequence)));
        }
        Operation::InteractiveRebase { entries, .. } => {
            let mut todo = RebaseTodo::default();
            for entry in entries {
                let count = match entry.action {
                    RebaseAction::Pick => &mut todo.pick,
                    RebaseAction::Reword => &mut todo.reword,
                    RebaseAction::Squash => &mut todo.squash,
                    RebaseAction::Fixup => &mut todo.fixup,
                    RebaseAction::Drop => &mut todo.drop,
                };
                *count += 1;
            }
            event.rebase_todo = Some(todo);
        }
        _ => {}
    }
    record(cx, Event::OperationFinished(Box::new(event)));
}

fn sequence_name(sequence: SequenceKind) -> &'static str {
    match sequence {
        SequenceKind::Merge => "merge",
        SequenceKind::Rebase => "rebase",
        SequenceKind::CherryPick => "cherry_pick",
        SequenceKind::Revert => "revert",
    }
}

pub fn conflict_side(side: ConflictSide) -> ryft_telemetry::event::ConflictChoice {
    match side {
        ConflictSide::Ours => ryft_telemetry::event::ConflictChoice::Ours,
        ConflictSide::Theirs => ryft_telemetry::event::ConflictChoice::Theirs,
    }
}

pub fn duration_ms(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// Where the panic hook writes, set while recording.
fn panic_target() -> MutexGuard<'static, Option<(PathBuf, String)>> {
    static TARGET: Mutex<Option<(PathBuf, String)>> = Mutex::new(None);
    TARGET
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Writes a pending panic for the next launch, then runs the previous hook
/// so the panic is still printed. Only the code location is kept: panic
/// messages can quote user data.
fn install_panic_hook() {
    static INSTALLED: Once = Once::new();
    static MAIN_THREAD: OnceLock<std::thread::ThreadId> = OnceLock::new();
    MAIN_THREAD.get_or_init(|| std::thread::current().id());
    INSTALLED.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            record_panic(info, MAIN_THREAD.get());
            previous(info);
        }));
    });
}

fn record_panic(info: &std::panic::PanicHookInfo<'_>, main_thread: Option<&std::thread::ThreadId>) {
    let target = panic_target().clone();
    if let (Some((directory, session_id)), Some(location)) = (target, info.location()) {
        let thread = if main_thread == Some(&std::thread::current().id()) {
            Thread::Main
        } else {
            Thread::Background
        };
        let panic = PendingPanic {
            session_id,
            location: sanitize_location(location.file(), location.line()),
            thread,
            at: Timestamp::now(),
        };
        if let Err(error) = write_pending_panic(&directory, &panic) {
            eprintln!("couldn't record the panic for telemetry: {error}");
        }
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use gpui_kit::App;
    use ryft_github::test_support::{MockServer, reply};
    use ryft_telemetry::{Event, InstallKind};

    use super::{Options, Telemetry, directory, lock, start};

    /// Starts telemetry against a mock website that accepts every batch.
    pub(crate) fn start_with_mock_server(cx: &mut App) -> MockServer {
        let server = MockServer::start(|_, _| reply(202, r#"{"accepted":1,"rejected":0}"#))
            .expect("the mock website starts");
        let options = Options {
            directory: directory(cx),
            endpoint: format!("{}/api/telemetry", server.base()),
            install_kind: InstallKind::Development,
        };
        start(options, cx);
        server
    }

    pub(crate) fn queued_events(cx: &App) -> Vec<Event> {
        lock(&cx.global::<Telemetry>().shared)
            .queue
            .events()
            .map(|queued| queued.event.clone())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use gpui_kit::{
        TestAppContext,
        test::{TestAppContextExt as _, TestWindowExt as _},
    };
    use ryft_git::test_support::{TestRepo, file_url};

    use super::{test_support::*, *};
    use crate::{
        keyed_id,
        workspace::tests::{init_test_app, open_workspace},
    };

    const TIMEOUT: Duration = Duration::from_secs(30);

    #[test]
    fn the_environment_can_turn_telemetry_off() {
        assert_eq!(Blocker::from_environment(None, None, false), None);
        assert_eq!(
            Blocker::from_environment(Some("1"), None, false),
            Some(Blocker::DoNotTrack)
        );
        assert_eq!(Blocker::from_environment(Some("0"), None, false), None);
        assert_eq!(
            Blocker::from_environment(None, Some("0"), false),
            Some(Blocker::EnvironmentVariable)
        );
        assert_eq!(
            Blocker::from_environment(None, None, true),
            Some(Blocker::DevelopmentBuild)
        );
        assert_eq!(Blocker::from_environment(None, Some("1"), true), None);
        assert_eq!(
            Blocker::from_environment(Some("true"), Some("1"), false),
            Some(Blocker::DoNotTrack)
        );
    }

    #[gpui_kit::test]
    async fn a_failed_push_is_recorded_without_names(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let config_dir = tempfile::tempdir().unwrap();
        // The notice stays unseen, so no timer flush empties the queue.
        let server = cx.update(|cx| {
            init_test_app(config_dir.path(), cx);
            start_with_mock_server(cx)
        });
        let repo = TestRepo::new().unwrap();
        repo.write("a.txt", "one\n").unwrap();
        let head = repo.commit_all("Initial").unwrap().to_string();
        repo.git(&["checkout", "-q", "-b", "secret-branch-name"])
            .unwrap();
        let missing = tempfile::tempdir().unwrap();
        let remote_url = file_url(&missing.path().join("secret-remote-path.git"));
        repo.git(&["remote", "add", "secret-remote-name", &remote_url])
            .unwrap();

        let (handle, _) = open_workspace(&repo, cx);
        cx.wait_for(handle, TIMEOUT, |window, _| {
            window
                .try_find(keyed_id("commit-row", head.clone()))
                .is_some()
                && window.find("push-button").disabled() != Some(true)
        })
        .await;
        cx.update_window(handle, |_, window, cx| window.click("push-button", cx))
            .unwrap();
        let push = |cx: &App| {
            queued_events(cx).into_iter().find_map(|event| match event {
                Event::OperationFinished(finished) if finished.kind.as_str() == "push" => {
                    Some(finished)
                }
                _ => None,
            })
        };
        cx.wait_for(handle, TIMEOUT, |_, cx| push(cx).is_some())
            .await;

        let (push, directory) = cx.update(|cx| {
            save_queue(cx);
            (push(cx), directory(cx))
        });
        let push = push.unwrap();
        assert_eq!(push.outcome, Outcome::Failed);
        assert_eq!(push.trigger, Trigger::User);
        assert!(push.error_kind.is_some());

        let mut queue = Queue::load(&directory);
        let mut serialized = queue.to_jsonl();
        for batch in transport::build_batches(&mut queue, "install", Utc::now()) {
            serialized.push_str(&batch.to_json().unwrap());
        }
        assert!(serialized.contains("\"push\""));
        let workdir = repo.workdir().to_string_lossy().into_owned();
        // The workdir itself is named `repo`; its temporary parent is unique.
        let unique_directory = repo
            .workdir()
            .parent()
            .and_then(|parent| parent.file_name())
            .unwrap()
            .to_string_lossy()
            .into_owned();
        for secret in [
            workdir.as_str(),
            unique_directory.as_str(),
            "secret-branch-name",
            "secret-remote-name",
            "secret-remote-path",
        ] {
            assert!(!serialized.contains(secret), "{secret} was queued");
        }
        assert!(server.requests().is_empty());
    }

    #[gpui_kit::test]
    async fn nothing_is_sent_before_the_notice(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let config_dir = tempfile::tempdir().unwrap();
        let server = cx.update(|cx| {
            init_test_app(config_dir.path(), cx);
            let server = start_with_mock_server(cx);
            record(cx, Event::RepositoryInitialized {});
            server
        });
        assert!(cx.update(tick).is_none());
        assert!(server.requests().is_empty());

        cx.update(mark_notice_seen);
        cx.update(tick).expect("a flush after the notice").await;
        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].body.contains("repository_initialized"));
        assert!(cx.update(|cx| queued_events(cx).is_empty()));
    }

    #[gpui_kit::test]
    async fn a_pending_panic_is_queued_at_start(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let config_dir = tempfile::tempdir().unwrap();
        let directory = cx.update(|cx| {
            init_test_app(config_dir.path(), cx);
            directory(cx)
        });
        let location = sanitize_location("crates/ryft/src/workspace.rs", 42);
        write_pending_panic(
            &directory,
            &PendingPanic {
                session_id: uuid::Uuid::new_v4().to_string(),
                location: location.clone(),
                thread: Thread::Background,
                at: Timestamp::now(),
            },
        )
        .unwrap();

        let _server = cx.update(start_with_mock_server);
        let events = cx.update(|cx| queued_events(cx));
        assert_eq!(
            events,
            vec![Event::Panic {
                location,
                thread: Thread::Background,
            }]
        );
        assert!(take_pending_panic(&directory).is_none());
    }
}
