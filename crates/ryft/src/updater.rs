//! Finds new releases on the Ryft website, downloads and verifies them in the
//! background, and installs them when the user restarts.

use std::{
    fs,
    io::{self, Read as _},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

use gpui_kit::component::{
    Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    notification::Notification,
};
use gpui_kit::{App, AppContext as _, AsyncApp, Global, SharedString, Task};
use ryft_github::{Endpoints, GitHubError, Release, RepoSlug};
use ryft_telemetry::{
    Event,
    event::{ErrorArea, Outcome as TelemetryOutcome, UpdateResult, UpdateStage, UpdateTrigger},
};
use semver::Version;
use sha2::{Digest as _, Sha256};

use crate::{ResultExt as _, workspace::AppServices};

pub const UPDATE_OWNER: &str = "sympact06";
pub const UPDATE_REPOSITORY: &str = "Ryft";
/// The website serves the release feed in the shape of the GitHub Releases
/// API, so this base stands in for `api.github.com` and requests keep the
/// `/repos/{owner}/{repo}/releases/latest` path. `RYFT_UPDATE_API_URL`
/// overrides it at runtime.
pub const UPDATE_API_URL: &str = "https://ryft.accesshlabs.com/api/updates";
/// `CFBundleIdentifier` of Ryft's macOS app (`script/bundle-macos.sh`).
const BUNDLE_IDENTIFIER: &str = "dev.ryft.Ryft";
const FIRST_CHECK_DELAY: Duration = Duration::from_secs(10);
const CHECK_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);

/// How the running copy of Ryft was installed, which decides how it updates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InstallKind {
    MacBundle(PathBuf),
    /// Installed by Ryft's Inno Setup installer, which updates it in place.
    WindowsSetup,
}

#[derive(Clone, Debug, PartialEq)]
pub enum UpdateStatus {
    Idle,
    Checking,
    UpToDate,
    Downloading {
        version: Version,
        progress: Option<f32>,
    },
    Ready {
        version: Version,
        staged: PathBuf,
    },
    Installing {
        version: Version,
    },
    /// A newer release that Ryft can't install itself.
    Available {
        version: Version,
        release_url: SharedString,
    },
    Failed(SharedString),
}

pub struct UpdaterConfig {
    pub endpoints: Endpoints,
    /// Where the Windows installer's checksum is read from the GitHub release.
    pub github: Endpoints,
    pub current_version: Version,
    pub install: Option<InstallKind>,
    pub staging_directory: PathBuf,
}

pub struct Updater {
    config: UpdaterConfig,
    status: UpdateStatus,
    notified_ready: Option<Version>,
    notified_available: Option<Version>,
    check_task: Task<()>,
    schedule_task: Task<()>,
}

impl Global for Updater {}

impl Updater {
    pub fn new(config: UpdaterConfig) -> Self {
        Self {
            config,
            status: UpdateStatus::Idle,
            notified_ready: None,
            notified_available: None,
            check_task: Task::ready(()),
            schedule_task: Task::ready(()),
        }
    }

    pub fn status(&self) -> &UpdateStatus {
        &self.status
    }
}

struct UpdateNotification;

pub(crate) fn release_version(tag: &str) -> Option<Version> {
    Version::parse(tag.trim().trim_start_matches('v')).ok()
}

/// Release asset names that install on `os`/`arch` (`std::env::consts`
/// values), most specific first.
pub(crate) fn asset_names(version: &Version, os: &str, arch: &str) -> Vec<String> {
    match (os, arch) {
        ("macos", "aarch64") => vec![
            format!("Ryft-{version}-macos-arm64.zip"),
            format!("Ryft-{version}-macos-universal.zip"),
        ],
        ("macos", "x86_64") => vec![
            format!("Ryft-{version}-macos-x86_64.zip"),
            format!("Ryft-{version}-macos-universal.zip"),
        ],
        ("windows", "x86_64") => vec![format!("Ryft-{version}-windows-x86_64-setup.exe")],
        _ => Vec::new(),
    }
}

/// The `.app` bundle containing `executable`. A translocated app runs from a
/// read-only random path, so it can't replace itself.
pub(crate) fn bundle_path(executable: &Path) -> Option<PathBuf> {
    if executable
        .components()
        .any(|component| component.as_os_str() == "AppTranslocation")
    {
        return None;
    }
    let macos = executable.parent()?;
    let contents = macos.parent()?;
    let bundle = contents.parent()?;
    let is_bundle = macos.file_name()? == "MacOS"
        && contents.file_name()? == "Contents"
        && bundle.extension()? == "app";
    is_bundle.then(|| bundle.to_path_buf())
}

pub fn status_text(status: &UpdateStatus) -> SharedString {
    match status {
        UpdateStatus::Idle => "Not checked yet".into(),
        UpdateStatus::Checking => "Checking for updates…".into(),
        UpdateStatus::UpToDate => "Ryft is up to date".into(),
        UpdateStatus::Downloading {
            version,
            progress: Some(progress),
        } => format!(
            "Downloading Ryft {version}… {}%",
            (progress * 100.).round() as u32
        )
        .into(),
        UpdateStatus::Downloading {
            version,
            progress: None,
        } => format!("Downloading Ryft {version}…").into(),
        UpdateStatus::Ready { version, .. } => format!("Ryft {version} is ready to install").into(),
        UpdateStatus::Installing { version } => format!("Installing Ryft {version}…").into(),
        UpdateStatus::Available { version, .. } => {
            format!("Ryft {version} is available to download").into()
        }
        UpdateStatus::Failed(message) => message.clone(),
    }
}

/// Whether this copy runs from a macOS `.app` bundle.
pub fn is_mac_bundle() -> bool {
    install_kind().is_some_and(|kind| matches!(kind, InstallKind::MacBundle(_)))
}

fn install_kind() -> Option<InstallKind> {
    let executable = std::env::current_exe()
        .log_err()?
        .canonicalize()
        .log_err()?;
    install_kind_for(std::env::consts::OS, &executable)
}

/// macOS bundles and copies installed by Ryft's Windows installer update
/// themselves. Other copies link to the release so the user installs it.
fn install_kind_for(os: &str, executable: &Path) -> Option<InstallKind> {
    match os {
        "macos" => bundle_path(executable).map(InstallKind::MacBundle),
        // Inno Setup's uninstaller sits only next to the copies it installed.
        "windows" => executable
            .parent()?
            .join("unins000.exe")
            .exists()
            .then_some(InstallKind::WindowsSetup),
        _ => None,
    }
}

/// The Developer ID team that signed `bundle`; `None` for ad hoc signatures.
fn team_identifier(bundle: &Path) -> Option<String> {
    let output = Command::new("/usr/bin/codesign")
        .args(["-dv", "--verbose=2"])
        .arg(bundle)
        .output()
        .log_err()?;
    String::from_utf8_lossy(&output.stderr)
        .lines()
        .find_map(|line| line.strip_prefix("TeamIdentifier="))
        .map(str::trim)
        .filter(|team| !team.is_empty() && *team != "not set")
        .map(str::to_string)
}

fn verify_bundle(app: &Path, version: &Version, team: &str) -> Result<(), String> {
    // The leading `=` makes codesign read requirement text rather than a file.
    let signed = Command::new("/usr/bin/codesign")
        .args(["--verify", "--deep", "--strict", "-R"])
        .arg(format!(
            "=anchor apple generic and certificate leaf[subject.OU] = \"{team}\""
        ))
        .arg(app)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    if !signed {
        return Err("The downloaded update isn't signed by Ryft's developer.".into());
    }
    let identifier = info_value(app, "CFBundleIdentifier")?;
    let found = info_value(app, "CFBundleShortVersionString")?;
    check_bundle_info(&identifier, &found, version)
}

/// Reads `key` from the bundle's `Info.plist`.
fn info_value(app: &Path, key: &str) -> Result<String, String> {
    let output = Command::new("/usr/bin/plutil")
        .args(["-extract", key, "raw", "-o", "-"])
        .arg(app.join("Contents/Info.plist"))
        .output()
        .map_err(|error| format!("Couldn't read the update's {key}: {error}"))?;
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Checks that a bundle is Ryft, by bundle identifier, at `version`.
fn check_bundle_info(identifier: &str, found: &str, version: &Version) -> Result<(), String> {
    if identifier != BUNDLE_IDENTIFIER {
        return Err(format!("The downloaded update is {identifier}, not Ryft."));
    }
    if found != version.to_string() {
        return Err(format!(
            "The downloaded update is version {found}, expected {version}."
        ));
    }
    Ok(())
}

fn remove_dir_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_dir_all(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn prepare_error(error: io::Error) -> (UpdateStage, String) {
    (
        UpdateStage::Download,
        format!("Couldn't prepare the update: {error}"),
    )
}

/// Calls `on_progress` with the downloaded fraction when the size is known.
fn fraction_reporter(mut on_progress: impl FnMut(f32)) -> impl FnMut(u64, Option<u64>) {
    move |done, total| {
        if let Some(total) = total.filter(|total| *total > 0) {
            on_progress(done as f32 / total as f32);
        }
    }
}

/// Downloads, unpacks and verifies the macOS release into `directory`
/// (`staging/<version>`), reusing an earlier verified download.
fn prepare_mac_update(
    asset_url: &str,
    directory: &Path,
    version: &Version,
    team: &str,
    on_progress: impl FnMut(f32),
) -> Result<PathBuf, (UpdateStage, String)> {
    let app = directory.join("Ryft.app");
    if app.exists() && verify_bundle(&app, version, team).is_ok() {
        return Ok(app);
    }
    remove_dir_if_present(directory).map_err(prepare_error)?;
    fs::create_dir_all(directory).map_err(prepare_error)?;
    let archive = directory.join("Ryft.zip");
    ryft_github::download_to_file(asset_url, &archive, fraction_reporter(on_progress))
        .map_err(|error| (UpdateStage::Download, error.to_string()))?;
    let unpacked = Command::new("/usr/bin/ditto")
        .args(["-x", "-k"])
        .arg(&archive)
        .arg(directory)
        .status()
        .is_ok_and(|status| status.success());
    if !unpacked {
        return Err((UpdateStage::Download, "Couldn't unpack the update.".into()));
    }
    if !app.is_dir() {
        return Err((
            UpdateStage::Verify,
            "The update archive doesn't contain Ryft.app.".into(),
        ));
    }
    if let Err(message) = verify_bundle(&app, version, team) {
        fs::remove_dir_all(directory).log_err();
        return Err((UpdateStage::Verify, message));
    }
    fs::remove_file(&archive).log_err();
    Ok(app)
}

/// The SHA-256 that GitHub computed for `file_name` in the release of
/// `version`. The Windows installer isn't code-signed, so it installs only
/// when the copy from the website matches the file uploaded to GitHub:
/// replacing it takes both the website and the GitHub release.
fn github_checksum(
    github: &Endpoints,
    version: &Version,
    file_name: &str,
) -> Result<String, String> {
    let slug = RepoSlug {
        owner: UPDATE_OWNER.into(),
        name: UPDATE_REPOSITORY.into(),
    };
    let release = match ryft_github::release_by_tag(github, &slug, &format!("v{version}")) {
        Ok(release) => release,
        // The website lists a release a few seconds before GitHub publishes it.
        Err(GitHubError::Api { status: 404, .. }) => {
            return Err(format!(
                "Ryft {version} isn't on GitHub yet. Try again in a few minutes."
            ));
        }
        Err(error) => return Err(error.to_string()),
    };
    release
        .assets
        .iter()
        .find(|asset| asset.name == file_name)
        .and_then(|asset| asset.digest.as_deref()?.strip_prefix("sha256:"))
        .filter(|hex| hex.len() == 64 && hex.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .map(str::to_ascii_lowercase)
        .ok_or_else(|| format!("GitHub has no checksum for {file_name}."))
}

fn sha256_hex(path: &Path) -> io::Result<String> {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    let mut hex = String::with_capacity(64);
    for byte in hasher.finalize().iter() {
        hex.push(char::from(HEX[usize::from(byte >> 4)]));
        hex.push(char::from(HEX[usize::from(byte & 0xf)]));
    }
    Ok(hex)
}

/// Downloads the Windows installer into `directory` (`staging/<version>`)
/// and checks it against GitHub's checksum, reusing an earlier verified
/// download.
fn prepare_windows_update(
    asset_url: &str,
    github: &Endpoints,
    version: &Version,
    directory: &Path,
    file_name: &str,
    on_progress: impl FnMut(f32),
) -> Result<PathBuf, (UpdateStage, String)> {
    let expected = github_checksum(github, version, file_name)
        .map_err(|message| (UpdateStage::Verify, message))?;
    let installer = directory.join(file_name);
    let verified = |path: &Path| sha256_hex(path).is_ok_and(|actual| actual == expected);
    if verified(&installer) {
        return Ok(installer);
    }
    remove_dir_if_present(directory).map_err(prepare_error)?;
    fs::create_dir_all(directory).map_err(prepare_error)?;
    ryft_github::download_to_file(asset_url, &installer, fraction_reporter(on_progress))
        .map_err(|error| (UpdateStage::Download, error.to_string()))?;
    if !verified(&installer) {
        fs::remove_dir_all(directory).log_err();
        return Err((
            UpdateStage::Verify,
            "The downloaded installer doesn't match the one published on GitHub.".into(),
        ));
    }
    Ok(installer)
}

/// Replaces the bundle at `target` with `staged`. The copy lands next to the
/// target first so that both renames stay on one volume and are atomic, and
/// `verify` checks that copy right before it replaces the installed app.
fn swap_bundle(
    staged: &Path,
    target: &Path,
    version: &Version,
    verify: impl FnOnce(&Path) -> Result<(), String>,
) -> Result<(), String> {
    let denied = || {
        format!(
            "macOS didn't allow Ryft to replace {}. Allow Ryft under System Settings → Privacy & Security → App Management, or download the update from the Ryft website.",
            target.display()
        )
    };
    let describe = |error: io::Error| {
        if error.kind() == io::ErrorKind::PermissionDenied {
            denied()
        } else {
            format!("Couldn't install the update: {error}")
        }
    };
    let parent = target.parent().ok_or_else(|| {
        format!(
            "Couldn't install the update: {} has no folder",
            target.display()
        )
    })?;
    let new = parent.join(format!(".Ryft-{version}-new.app"));
    let old = parent.join(format!(".Ryft-{version}-old.app"));
    remove_dir_if_present(&new).map_err(describe)?;
    remove_dir_if_present(&old).map_err(describe)?;
    let copied = Command::new("/usr/bin/ditto")
        .arg(staged)
        .arg(&new)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    if !copied {
        remove_dir_if_present(&new).log_err();
        return Err(denied());
    }
    if let Err(message) = verify(&new) {
        remove_dir_if_present(&new).log_err();
        return Err(message);
    }
    if let Err(error) = fs::rename(target, &old) {
        remove_dir_if_present(&new).log_err();
        return Err(describe(error));
    }
    if let Err(error) = fs::rename(&new, target) {
        fs::rename(&old, target).log_err();
        remove_dir_if_present(&new).log_err();
        return Err(describe(error));
    }
    fs::remove_dir_all(&old).log_err();
    Ok(())
}

/// Opens `bundle` once this process has exited.
fn relaunch_after_exit(bundle: &Path) -> io::Result<()> {
    Command::new("/bin/sh")
        .args([
            "-c",
            "while kill -0 \"$1\" 2>/dev/null; do sleep 0.2; done; exec /usr/bin/open \"$2\"",
            "ryft-relaunch",
        ])
        .arg(std::process::id().to_string())
        .arg(bundle)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    Ok(())
}

/// Removes staged downloads except versions `keep` accepts.
fn prune_staging(staging: &Path, keep: impl Fn(&Version) -> bool) {
    let Ok(entries) = fs::read_dir(staging) else {
        return;
    };
    for entry in entries.flatten() {
        let kept = entry
            .file_name()
            .to_str()
            .and_then(|name| Version::parse(name).ok())
            .is_some_and(|version| keep(&version));
        if kept {
            continue;
        }
        let path = entry.path();
        let removed = if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            fs::remove_dir_all(&path)
        } else {
            fs::remove_file(&path)
        };
        removed.log_err();
    }
}

/// Installs the updater and checks the Ryft website shortly after launch, then
/// every few hours while automatic checks are on.
pub fn init(cx: &mut App) {
    let api = std::env::var("RYFT_UPDATE_API_URL")
        .ok()
        .filter(|url| !url.is_empty())
        .unwrap_or_else(|| UPDATE_API_URL.to_string());
    let endpoints = Endpoints {
        api,
        ..Endpoints::default()
    };
    let current_version = Version::parse(env!("CARGO_PKG_VERSION"))
        .log_err()
        .unwrap_or(Version::new(0, 0, 0));
    let staging_directory = AppServices::global(cx)
        .config
        .cache_directory()
        .join("updates");
    cx.set_global(Updater::new(UpdaterConfig {
        endpoints,
        github: Endpoints::default(),
        current_version: current_version.clone(),
        install: None,
        staging_directory: staging_directory.clone(),
    }));
    let schedule_task = cx.spawn(async move |cx| {
        let install = cx
            .background_spawn(async move {
                prune_staging(&staging_directory, |version| version > &current_version);
                install_kind()
            })
            .await;
        cx.update(|cx| cx.global_mut::<Updater>().config.install = install);
        cx.background_executor().timer(FIRST_CHECK_DELAY).await;
        loop {
            cx.update(|cx| {
                if AppServices::global(cx).settings.check_for_updates {
                    check(false, cx);
                }
            });
            cx.background_executor().timer(CHECK_INTERVAL).await;
        }
    });
    cx.global_mut::<Updater>().schedule_task = schedule_task;
}

pub fn check_now(cx: &mut App) {
    check(true, cx);
}

/// What a check needs from the updater, copied so the task owns it.
struct CheckRequest {
    manual: bool,
    endpoints: Endpoints,
    github: Endpoints,
    current_version: Version,
    install: Option<InstallKind>,
    staging_directory: PathBuf,
}

enum Download {
    MacBundle {
        asset_url: String,
        team: String,
    },
    WindowsSetup {
        asset_url: String,
        file_name: String,
    },
}

fn check(manual: bool, cx: &mut App) {
    let Some(updater) = cx.try_global::<Updater>() else {
        return;
    };
    let status = updater.status.clone();
    let request = CheckRequest {
        manual,
        endpoints: updater.config.endpoints.clone(),
        github: updater.config.github.clone(),
        current_version: updater.config.current_version.clone(),
        install: updater.config.install.clone(),
        staging_directory: updater.config.staging_directory.clone(),
    };
    match status {
        UpdateStatus::Checking
        | UpdateStatus::Downloading { .. }
        | UpdateStatus::Installing { .. } => {
            if manual {
                notify(
                    Notification::info("An update check is already running."),
                    cx,
                );
            }
            return;
        }
        UpdateStatus::Ready { version, .. } => {
            if manual {
                notify(ready_notification(&version), cx);
            }
            return;
        }
        UpdateStatus::Idle
        | UpdateStatus::UpToDate
        | UpdateStatus::Available { .. }
        | UpdateStatus::Failed(_) => {}
    }
    set_status(UpdateStatus::Checking, cx);
    let check_task = cx.spawn(async move |cx| run_check(request, cx).await);
    cx.global_mut::<Updater>().check_task = check_task;
}

async fn run_check(request: CheckRequest, cx: &mut AsyncApp) {
    let manual = request.manual;
    let trigger = if manual {
        UpdateTrigger::Manual
    } else {
        UpdateTrigger::Automatic
    };
    let checked = move |result: UpdateResult, cx: &mut App| {
        crate::telemetry::record(cx, Event::UpdateChecked { trigger, result });
    };
    let endpoints = request.endpoints;
    let github = request.github;
    let bundle = match &request.install {
        Some(InstallKind::MacBundle(bundle)) => Some(bundle.clone()),
        Some(InstallKind::WindowsSetup) | None => None,
    };
    let (release, team) = cx
        .background_spawn(async move {
            let slug = RepoSlug {
                owner: UPDATE_OWNER.into(),
                name: UPDATE_REPOSITORY.into(),
            };
            let release = ryft_github::latest_release(&endpoints, &slug);
            (release, bundle.as_deref().and_then(team_identifier))
        })
        .await;
    let release = match release {
        Ok(release) => release,
        Err(GitHubError::Api { status: 404, .. }) => {
            cx.update(|cx| {
                checked(UpdateResult::UpToDate, cx);
                up_to_date(manual, &request.current_version, cx)
            });
            return;
        }
        Err(error) => {
            cx.update(|cx| {
                checked(UpdateResult::Failed, cx);
                fail(error.to_string(), manual, cx)
            });
            return;
        }
    };
    let Some(version) = release_version(&release.tag_name) else {
        let message = format!(
            "The latest release has an unexpected tag: {}",
            release.tag_name
        );
        cx.update(|cx| {
            checked(UpdateResult::Failed, cx);
            fail(message, manual, cx)
        });
        return;
    };
    if version <= request.current_version {
        cx.update(|cx| {
            checked(UpdateResult::UpToDate, cx);
            up_to_date(manual, &request.current_version, cx)
        });
        return;
    }
    let Some(download) = choose_download(&release, &version, request.install.as_ref(), team) else {
        let release_url = SharedString::from(release.html_url);
        cx.update(|cx| {
            checked(UpdateResult::Available, cx);
            set_status(
                UpdateStatus::Available {
                    version: version.clone(),
                    release_url: release_url.clone(),
                },
                cx,
            );
            let updater = cx.global_mut::<Updater>();
            let notify_user = manual || updater.notified_available.as_ref() != Some(&version);
            updater.notified_available = Some(version.clone());
            if notify_user {
                notify(available_notification(&version, release_url), cx);
            }
        });
        return;
    };

    cx.update(|cx| checked(UpdateResult::Available, cx));
    let download_started = std::time::Instant::now();
    let staging_directory = request.staging_directory;
    let directory = staging_directory.join(version.to_string());
    let keep = version.clone();
    cx.background_spawn(async move { prune_staging(&staging_directory, |other| other == &keep) })
        .await;
    cx.update(|cx| {
        set_status(
            UpdateStatus::Downloading {
                version: version.clone(),
                progress: None,
            },
            cx,
        )
    });
    let (sender, receiver) = smol::channel::unbounded::<f32>();
    let task_version = version.clone();
    let task = cx.background_spawn(async move {
        let mut last_percent = None;
        let on_progress = move |fraction: f32| {
            let percent = (fraction * 100.) as u32;
            if last_percent != Some(percent) {
                last_percent = Some(percent);
                if sender.try_send(fraction).is_err() {
                    tracing::debug!("update progress arrived after the check ended");
                }
            }
        };
        match download {
            Download::MacBundle { asset_url, team } => {
                prepare_mac_update(&asset_url, &directory, &task_version, &team, on_progress)
            }
            Download::WindowsSetup {
                asset_url,
                file_name,
            } => prepare_windows_update(
                &asset_url,
                &github,
                &task_version,
                &directory,
                &file_name,
                on_progress,
            ),
        }
    });
    // Ends when the download task finishes and drops the sender.
    while let Ok(fraction) = receiver.recv().await {
        cx.update(|cx| {
            set_status(
                UpdateStatus::Downloading {
                    version: version.clone(),
                    progress: Some(fraction),
                },
                cx,
            )
        });
    }
    let result = task.await;
    let duration_ms = crate::telemetry::duration_ms(download_started.elapsed());
    cx.update(|cx| match result {
        Ok(staged) => {
            crate::telemetry::record(
                cx,
                Event::UpdateDownloaded {
                    outcome: TelemetryOutcome::Succeeded,
                    duration_ms,
                },
            );
            tracing::info!("update {version} is ready to install");
            set_status(
                UpdateStatus::Ready {
                    version: version.clone(),
                    staged,
                },
                cx,
            );
            let updater = cx.global_mut::<Updater>();
            let notify_user = updater.notified_ready.as_ref() != Some(&version);
            updater.notified_ready = Some(version.clone());
            if notify_user {
                notify(ready_notification(&version), cx);
            }
        }
        // Shown even for automatic checks: nobody would notice otherwise.
        Err((stage, message)) => {
            crate::telemetry::record(
                cx,
                Event::UpdateDownloaded {
                    outcome: TelemetryOutcome::Failed,
                    duration_ms,
                },
            );
            crate::telemetry::record(cx, Event::UpdateFailed { stage });
            fail(message, true, cx)
        }
    });
}

/// The release asset this copy of Ryft can install, or `None` when it can
/// only point at the release page.
fn choose_download(
    release: &Release,
    version: &Version,
    install: Option<&InstallKind>,
    team: Option<String>,
) -> Option<Download> {
    let asset = asset_names(version, std::env::consts::OS, std::env::consts::ARCH)
        .into_iter()
        .find_map(|name| release.assets.iter().find(|asset| asset.name == name))?;
    match install? {
        InstallKind::MacBundle(_) => Some(Download::MacBundle {
            asset_url: asset.browser_download_url.clone(),
            team: team?,
        }),
        InstallKind::WindowsSetup => Some(Download::WindowsSetup {
            asset_url: asset.browser_download_url.clone(),
            file_name: asset.name.clone(),
        }),
    }
}

fn set_status(status: UpdateStatus, cx: &mut App) {
    cx.global_mut::<Updater>().status = status;
}

fn up_to_date(manual: bool, current_version: &Version, cx: &mut App) {
    tracing::info!("Ryft {current_version} is up to date");
    set_status(UpdateStatus::UpToDate, cx);
    if manual {
        notify(
            Notification::success(format!("Ryft {current_version} is the latest version."))
                .title("You're up to date"),
            cx,
        );
    }
}

fn fail(message: impl Into<SharedString>, notify_user: bool, cx: &mut App) {
    let message = message.into();
    tracing::warn!("update check failed: {message}");
    set_status(UpdateStatus::Failed(message.clone()), cx);
    if notify_user {
        crate::telemetry::error_shown(ErrorArea::Updater, None, cx);
        notify(
            Notification::error(message)
                .title("Update failed")
                .id1::<UpdateNotification>("failed"),
            cx,
        );
    }
}

pub fn restart_to_update(cx: &mut App) {
    let Some(updater) = cx.try_global::<Updater>() else {
        return;
    };
    let UpdateStatus::Ready { version, staged } = updater.status.clone() else {
        return;
    };
    let Some(install) = updater.config.install.clone() else {
        return;
    };
    let staging_directory = updater.config.staging_directory.clone();
    set_status(
        UpdateStatus::Installing {
            version: version.clone(),
        },
        cx,
    );
    match install {
        InstallKind::MacBundle(target) => {
            let install_task = cx.spawn(async move |cx| {
                let swapped = cx
                    .background_spawn(async move {
                        let team = team_identifier(&target)
                            .ok_or("Couldn't read the installed Ryft's signature.")?;
                        swap_bundle(&staged, &target, &version, |copy| {
                            verify_bundle(copy, &version, &team)
                        })?;
                        prune_staging(&staging_directory, |_| false);
                        relaunch_after_exit(&target).log_err();
                        Ok::<_, String>(())
                    })
                    .await;
                cx.update(|cx| match swapped {
                    Ok(()) => {
                        crate::telemetry::record(cx, Event::UpdateRestarted {});
                        cx.quit()
                    }
                    Err(message) => {
                        crate::telemetry::record(
                            cx,
                            Event::UpdateFailed {
                                stage: UpdateStage::Install,
                            },
                        );
                        fail(message, true, cx)
                    }
                });
            });
            cx.global_mut::<Updater>().check_task = install_task;
        }
        // The installer closes any Ryft still running and relaunches it from
        // its `[Run]` entry, which other silent installs such as WinGet's skip.
        InstallKind::WindowsSetup => {
            let started = Command::new(&staged)
                .args([
                    "/VERYSILENT",
                    "/SUPPRESSMSGBOXES",
                    "/NORESTART",
                    "/RELAUNCH=1",
                ])
                .spawn();
            match started {
                Ok(_) => {
                    crate::telemetry::record(cx, Event::UpdateRestarted {});
                    cx.quit()
                }
                Err(error) => {
                    crate::telemetry::record(
                        cx,
                        Event::UpdateFailed {
                            stage: UpdateStage::Install,
                        },
                    );
                    fail(format!("Couldn't start the installer: {error}"), true, cx)
                }
            }
        }
    }
}

fn notify(notification: Notification, cx: &mut App) {
    let Some(handle) = AppServices::global(cx).main_window else {
        return;
    };
    handle
        .update(cx, |_, window, cx| {
            window.push_notification(notification, cx)
        })
        .log_err();
}

fn ready_notification(version: &Version) -> Notification {
    Notification::info(format!(
        "Ryft {version} has been downloaded and is ready to install."
    ))
    .title("Update available")
    .id1::<UpdateNotification>("ready")
    .action(|_, _, cx| {
        Button::new("notification-restart-update")
            .small()
            .primary()
            .label("Restart to Update")
            .on_click(cx.listener(|notification, _, window, cx| {
                window.dispatch_action(Box::new(crate::RestartToUpdate), cx);
                notification.dismiss(window, cx);
            }))
    })
}

fn available_notification(version: &Version, release_url: SharedString) -> Notification {
    Notification::info(format!("Ryft {version} is available."))
        .title("Update available")
        .id1::<UpdateNotification>("available")
        .action(move |_, _, cx| {
            let release_url = release_url.clone();
            Button::new("notification-view-release")
                .small()
                .outline()
                .label("View Release")
                .on_click(cx.listener(move |notification, _, window, cx| {
                    cx.open_url(&release_url);
                    notification.dismiss(window, cx);
                }))
        })
}

#[cfg(test)]
mod tests {
    use std::{path::Path, time::Duration};

    use gpui_kit::{
        AppContext as _, TestAppContext, WindowOptions,
        test::{TestAppContextExt as _, TestWindowExt as _},
    };
    use ryft_github::test_support::{MockServer, reply};
    use semver::Version;
    use sha2::{Digest as _, Sha256};

    use super::{
        BUNDLE_IDENTIFIER, InstallKind, UpdateStatus, Updater, UpdaterConfig, asset_names,
        bundle_path, check_bundle_info, install_kind_for, prepare_windows_update, prune_staging,
        release_version,
    };
    use crate::{
        settings_window::{SettingsPage, SettingsView},
        workspace::tests::init_test_app,
    };

    #[test]
    fn installed_copies_update_themselves() {
        let bundle = Path::new("/Applications/Ryft.app/Contents/MacOS/ryft");
        assert_eq!(
            install_kind_for("macos", bundle),
            Some(InstallKind::MacBundle(
                Path::new("/Applications/Ryft.app").to_path_buf()
            ))
        );
        // Only copies with Inno Setup's uninstaller beside them were installed.
        let installed = tempfile::tempdir().unwrap();
        let executable = installed.path().join("ryft.exe");
        assert_eq!(install_kind_for("windows", &executable), None);
        std::fs::write(installed.path().join("unins000.exe"), "").unwrap();
        assert_eq!(
            install_kind_for("windows", &executable),
            Some(InstallKind::WindowsSetup)
        );
        assert_eq!(install_kind_for("linux", Path::new("/usr/bin/ryft")), None);
    }

    #[test]
    fn bundle_info_must_match_the_running_app() {
        let version = Version::new(9, 9, 0);
        assert_eq!(
            check_bundle_info(BUNDLE_IDENTIFIER, "9.9.0", &version),
            Ok(())
        );
        assert_eq!(
            check_bundle_info("com.example.Evil", "9.9.0", &version),
            Err("The downloaded update is com.example.Evil, not Ryft.".to_string())
        );
        assert_eq!(
            check_bundle_info(BUNDLE_IDENTIFIER, "9.8.0", &version),
            Err("The downloaded update is version 9.8.0, expected 9.9.0.".to_string())
        );
    }

    #[test]
    fn release_versions_accept_an_optional_v() {
        assert_eq!(release_version("v0.2.0"), Some(Version::new(0, 2, 0)));
        assert_eq!(release_version("0.2.0"), Some(Version::new(0, 2, 0)));
        assert_eq!(release_version("nightly"), None);
    }

    #[test]
    fn assets_match_platform_and_architecture() {
        let version = Version::new(0, 2, 0);
        assert_eq!(
            asset_names(&version, "macos", "aarch64"),
            vec![
                "Ryft-0.2.0-macos-arm64.zip",
                "Ryft-0.2.0-macos-universal.zip"
            ]
        );
        assert_eq!(
            asset_names(&version, "macos", "x86_64"),
            vec![
                "Ryft-0.2.0-macos-x86_64.zip",
                "Ryft-0.2.0-macos-universal.zip"
            ]
        );
        assert_eq!(
            asset_names(&version, "windows", "x86_64"),
            vec!["Ryft-0.2.0-windows-x86_64-setup.exe"]
        );
        assert!(asset_names(&version, "linux", "x86_64").is_empty());
    }

    #[test]
    fn bundle_paths_come_from_the_app_executable() {
        assert_eq!(
            bundle_path(Path::new("/Applications/Ryft.app/Contents/MacOS/ryft")),
            Some(Path::new("/Applications/Ryft.app").to_path_buf())
        );
        assert_eq!(
            bundle_path(Path::new("/Users/a/Ryft/target/debug/ryft")),
            None
        );
        assert_eq!(
            bundle_path(Path::new(
                "/private/var/folders/x/AppTranslocation/ABC/d/Ryft.app/Contents/MacOS/ryft"
            )),
            None
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn swapping_replaces_the_bundle_and_cleans_up() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("target");
        let staged = directory.path().join("staged");
        std::fs::create_dir_all(target.join("Ryft.app/Contents")).unwrap();
        std::fs::create_dir_all(staged.join("Ryft.app/Contents")).unwrap();
        std::fs::write(target.join("Ryft.app/Contents/old.txt"), "old").unwrap();
        std::fs::write(staged.join("Ryft.app/Contents/new.txt"), "new").unwrap();

        super::swap_bundle(
            &staged.join("Ryft.app"),
            &target.join("Ryft.app"),
            &Version::new(9, 9, 0),
            |_| Ok(()),
        )
        .unwrap();

        assert!(target.join("Ryft.app/Contents/new.txt").exists());
        assert!(!target.join("Ryft.app/Contents/old.txt").exists());
        let leftovers: Vec<_> = std::fs::read_dir(&target)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(".Ryft-"))
            .collect();
        assert!(leftovers.is_empty());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn swapping_keeps_the_bundle_when_the_copy_fails_verification() {
        let directory = tempfile::tempdir().unwrap();
        let staged = directory.path().join("staged/Ryft.app");
        let target = directory.path().join("target/Ryft.app");
        std::fs::create_dir_all(staged.join("Contents")).unwrap();
        std::fs::create_dir_all(target.join("Contents")).unwrap();
        std::fs::write(target.join("Contents/old.txt"), "old").unwrap();

        assert_eq!(
            super::swap_bundle(&staged, &target, &Version::new(9, 9, 0), |_| Err(
                "rejected".to_string()
            )),
            Err("rejected".to_string())
        );
        assert!(target.join("Contents/old.txt").exists());
        let leftovers = std::fs::read_dir(directory.path().join("target"))
            .unwrap()
            .count();
        assert_eq!(leftovers, 1);
    }

    #[test]
    fn prune_staging_keeps_only_requested_versions() {
        let directory = tempfile::tempdir().unwrap();
        for name in ["0.1.0", "9.9.0", "junk"] {
            std::fs::create_dir_all(directory.path().join(name)).unwrap();
        }
        let current = Version::new(0, 1, 0);
        prune_staging(directory.path(), |version| version > &current);
        let mut remaining: Vec<_> = std::fs::read_dir(directory.path())
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        remaining.sort();
        assert_eq!(remaining, vec!["9.9.0"]);
    }

    async fn check_from_settings(
        server: &MockServer,
        config_dir: &Path,
        cx: &mut TestAppContext,
        done: fn(&UpdateStatus) -> bool,
    ) -> UpdateStatus {
        cx.executor().allow_parking();
        cx.update(|cx| {
            init_test_app(config_dir, cx);
            cx.set_global(Updater::new(UpdaterConfig {
                endpoints: server.endpoints(),
                github: server.endpoints(),
                current_version: Version::new(0, 1, 0),
                install: None,
                staging_directory: config_dir.join("updates"),
            }));
        });
        let (handle, _) = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| SettingsView::new(SettingsPage::General, window, cx))
            })
            .unwrap()
        });
        let timeout = Duration::from_secs(30);
        cx.wait_for(handle, timeout, |window, _| {
            window.try_find("settings-check-now").is_some()
        })
        .await;
        cx.update_window(handle, |_, window, cx| {
            window.click("settings-check-now", cx)
        })
        .unwrap();
        cx.wait_for(handle, timeout, |_, cx| {
            done(cx.global::<Updater>().status())
        })
        .await;
        cx.update(|cx| cx.global::<Updater>().status().clone())
    }

    #[gpui_kit::test]
    async fn check_now_finds_a_newer_release(cx: &mut TestAppContext) {
        let server = MockServer::start(|request, _| {
            if request.path == "/repos/sympact06/Ryft/releases/latest" {
                reply(
                    200,
                    r#"{"tag_name":"v9.9.0","name":null,"html_url":"https://github.com/sympact06/Ryft/releases/tag/v9.9.0","assets":[]}"#,
                )
            } else {
                reply(404, r#"{"message":"Not Found"}"#)
            }
        })
        .unwrap();
        let config_dir = tempfile::tempdir().unwrap();
        let status = check_from_settings(&server, config_dir.path(), cx, |status| {
            matches!(status, UpdateStatus::Available { .. })
        })
        .await;
        assert_eq!(
            status,
            UpdateStatus::Available {
                version: Version::new(9, 9, 0),
                release_url: "https://github.com/sympact06/Ryft/releases/tag/v9.9.0".into(),
            }
        );
        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].path, "/repos/sympact06/Ryft/releases/latest");
    }

    #[gpui_kit::test]
    async fn missing_releases_count_as_up_to_date(cx: &mut TestAppContext) {
        let server = MockServer::start(|_, _| reply(404, r#"{"message":"Not Found"}"#)).unwrap();
        let config_dir = tempfile::tempdir().unwrap();
        let status = check_from_settings(&server, config_dir.path(), cx, |status| {
            matches!(status, UpdateStatus::UpToDate)
        })
        .await;
        assert_eq!(status, UpdateStatus::UpToDate);
    }

    const INSTALLER: &str = "Ryft-9.9.0-windows-x86_64-setup.exe";

    fn sha256(bytes: &str) -> String {
        Sha256::digest(bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    /// Serves `bytes` as the installer on the website, and a GitHub release
    /// of 9.9.0 whose installer has `digest`, unless `digest` is `None`.
    fn installer_server(bytes: &'static str, digest: Option<Option<String>>) -> MockServer {
        let release = digest.map(|digest| {
            serde_json::json!({
                "tag_name": "v9.9.0",
                "name": null,
                "html_url": "https://github.com/sympact06/Ryft/releases/tag/v9.9.0",
                "assets": [{
                    "name": INSTALLER,
                    "browser_download_url": "https://github.com/unused",
                    "size": bytes.len(),
                    "digest": digest,
                }],
            })
            .to_string()
        });
        MockServer::start(move |request, _| match (request.path.as_str(), &release) {
            ("/setup.exe", _) => reply(200, bytes),
            ("/repos/sympact06/Ryft/releases/tags/v9.9.0", Some(release)) => reply(200, release),
            _ => reply(404, r#"{"message":"Not Found"}"#),
        })
        .unwrap()
    }

    /// Prepares 9.9.0 from `server` into a new staging directory, returning
    /// the installer's contents and the progress reported.
    fn prepare_installer(server: &MockServer) -> Result<(String, Vec<f32>), String> {
        let directory = tempfile::tempdir().unwrap();
        let staged = directory.path().join("9.9.0");
        let mut progress = Vec::new();
        let result = prepare_windows_update(
            &format!("{}/setup.exe", server.base()),
            &server.endpoints(),
            &Version::new(9, 9, 0),
            &staged,
            INSTALLER,
            |fraction| progress.push(fraction),
        );
        match result {
            Ok(installer) => {
                assert_eq!(installer, staged.join(INSTALLER));
                Ok((std::fs::read_to_string(installer).unwrap(), progress))
            }
            Err((_, message)) => {
                assert!(!staged.join(INSTALLER).exists());
                Err(message)
            }
        }
    }

    #[test]
    fn windows_installers_must_match_their_github_release() {
        let checksum = Some(Some(format!("sha256:{}", sha256("installer bytes"))));
        let (installer, progress) =
            prepare_installer(&installer_server("installer bytes", checksum.clone())).unwrap();
        assert_eq!(installer, "installer bytes");
        assert_eq!(progress.last(), Some(&1.0));

        assert_eq!(
            prepare_installer(&installer_server("other bytes", checksum)),
            Err("The downloaded installer doesn't match the one published on GitHub.".into())
        );

        let unchecked = installer_server("installer bytes", Some(None));
        assert_eq!(
            prepare_installer(&unchecked),
            Err(format!("GitHub has no checksum for {INSTALLER}."))
        );
        assert!(
            unchecked
                .requests()
                .iter()
                .all(|request| request.path != "/setup.exe")
        );

        assert_eq!(
            prepare_installer(&installer_server("installer bytes", None)),
            Err("Ryft 9.9.0 isn't on GitHub yet. Try again in a few minutes.".into())
        );
    }
}
