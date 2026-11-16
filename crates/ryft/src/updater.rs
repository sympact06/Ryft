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
const FIRST_CHECK_DELAY: Duration = Duration::from_secs(10);
const CHECK_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);

/// How the running copy of Ryft was installed, which decides how it updates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InstallKind {
    MacBundle(PathBuf),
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
        ("windows", _) => vec![format!("Ryft-{version}-windows-x86_64-setup.exe")],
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

fn install_kind() -> Option<InstallKind> {
    let executable = std::env::current_exe()
        .log_err()?
        .canonicalize()
        .log_err()?;
    if cfg!(target_os = "macos") {
        bundle_path(&executable).map(InstallKind::MacBundle)
    } else if cfg!(target_os = "windows")
        // Inno Setup's uninstaller sits only next to installed copies.
        && executable.parent()?.join("unins000.exe").exists()
    {
        Some(InstallKind::WindowsSetup)
    } else {
        None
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
    let output = Command::new("/usr/bin/plutil")
        .args(["-extract", "CFBundleShortVersionString", "raw", "-o", "-"])
        .arg(app.join("Contents/Info.plist"))
        .output()
        .map_err(|error| format!("Couldn't read the update's version: {error}"))?;
    let found = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if found != version.to_string() {
        return Err(format!(
            "The downloaded update is version {found}, expected {version}."
        ));
    }
    Ok(())
}

fn sha256_hex(path: &Path) -> io::Result<String> {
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
    for byte in hasher.finalize() {
        hex.push_str(&format!("{byte:02x}"));
    }
    Ok(hex)
}

fn verify_checksum(file: &Path, checksum_text: &str) -> Result<(), String> {
    let expected = checksum_text
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_lowercase();
    if expected.len() != 64
        || !expected
            .chars()
            .all(|character| character.is_ascii_hexdigit())
    {
        return Err("The release has no valid checksum for the installer.".into());
    }
    let actual = sha256_hex(file)
        .map_err(|error| format!("Couldn't read the downloaded installer: {error}"))?;
    if actual != expected {
        return Err("The downloaded installer doesn't match its checksum.".into());
    }
    Ok(())
}

fn remove_dir_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_dir_all(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn prepare_error(error: io::Error) -> String {
    format!("Couldn't prepare the update: {error}")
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
) -> Result<PathBuf, String> {
    let app = directory.join("Ryft.app");
    if app.exists() && verify_bundle(&app, version, team).is_ok() {
        return Ok(app);
    }
    remove_dir_if_present(directory).map_err(prepare_error)?;
    fs::create_dir_all(directory).map_err(prepare_error)?;
    let archive = directory.join("Ryft.zip");
    ryft_github::download_to_file(asset_url, &archive, fraction_reporter(on_progress))
        .map_err(|error| error.to_string())?;
    let unpacked = Command::new("/usr/bin/ditto")
        .args(["-x", "-k"])
        .arg(&archive)
        .arg(directory)
        .status()
        .is_ok_and(|status| status.success());
    if !unpacked {
        return Err("Couldn't unpack the update.".into());
    }
    if !app.is_dir() {
        return Err("The update archive doesn't contain Ryft.app.".into());
    }
    if let Err(message) = verify_bundle(&app, version, team) {
        fs::remove_dir_all(directory).log_err();
        return Err(message);
    }
    fs::remove_file(&archive).log_err();
    Ok(app)
}

/// Downloads the Windows installer into `directory` and checks it against
/// the release's published SHA-256, reusing an earlier verified download.
fn prepare_windows_update(
    asset_url: &str,
    checksum_url: &str,
    directory: &Path,
    file_name: &str,
    on_progress: impl FnMut(f32),
) -> Result<PathBuf, String> {
    let checksum = ryft_github::download(checksum_url).map_err(|error| error.to_string())?;
    let checksum = String::from_utf8_lossy(&checksum);
    let installer = directory.join(file_name);
    if installer.exists() && verify_checksum(&installer, &checksum).is_ok() {
        return Ok(installer);
    }
    remove_dir_if_present(directory).map_err(prepare_error)?;
    fs::create_dir_all(directory).map_err(prepare_error)?;
    ryft_github::download_to_file(asset_url, &installer, fraction_reporter(on_progress))
        .map_err(|error| error.to_string())?;
    if let Err(message) = verify_checksum(&installer, &checksum) {
        fs::remove_file(&installer).log_err();
        return Err(message);
    }
    Ok(installer)
}

/// Replaces the bundle at `target` with `staged`. The copy lands next to the
/// target first so that both renames stay on one volume and are atomic.
fn swap_bundle(staged: &Path, target: &Path, version: &Version) -> Result<(), String> {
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
        checksum_url: String,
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
    let endpoints = request.endpoints;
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
            cx.update(|cx| up_to_date(manual, &request.current_version, cx));
            return;
        }
        Err(error) => {
            cx.update(|cx| fail(error.to_string(), manual, cx));
            return;
        }
    };
    let Some(version) = release_version(&release.tag_name) else {
        let message = format!(
            "The latest release has an unexpected tag: {}",
            release.tag_name
        );
        cx.update(|cx| fail(message, manual, cx));
        return;
    };
    if version <= request.current_version {
        cx.update(|cx| up_to_date(manual, &request.current_version, cx));
        return;
    }
    let Some(download) = choose_download(&release, &version, request.install.as_ref(), team) else {
        let release_url = SharedString::from(release.html_url);
        cx.update(|cx| {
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
                checksum_url,
                file_name,
            } => prepare_windows_update(
                &asset_url,
                &checksum_url,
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
    cx.update(|cx| match result {
        Ok(staged) => {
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
        Err(message) => fail(message, true, cx),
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
        InstallKind::WindowsSetup => {
            let checksum_name = format!("{}.sha256", asset.name);
            let checksum = release
                .assets
                .iter()
                .find(|candidate| candidate.name == checksum_name)?;
            Some(Download::WindowsSetup {
                asset_url: asset.browser_download_url.clone(),
                checksum_url: checksum.browser_download_url.clone(),
                file_name: asset.name.clone(),
            })
        }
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
                        swap_bundle(&staged, &target, &version)?;
                        prune_staging(&staging_directory, |_| false);
                        relaunch_after_exit(&target).log_err();
                        Ok::<_, String>(())
                    })
                    .await;
                cx.update(|cx| match swapped {
                    Ok(()) => cx.quit(),
                    Err(message) => fail(message, true, cx),
                });
            });
            cx.global_mut::<Updater>().check_task = install_task;
        }
        // The installer closes any Ryft still running and relaunches it from
        // its `[Run]` entry.
        InstallKind::WindowsSetup => match Command::new(&staged)
            .args([
                "/VERYSILENT",
                "/SUPPRESSMSGBOXES",
                "/NORESTART",
                "/RELAUNCH=1",
            ])
            .spawn()
        {
            Ok(_) => cx.quit(),
            Err(error) => fail(format!("Couldn't start the installer: {error}"), true, cx),
        },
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
        UpdateStatus, Updater, UpdaterConfig, asset_names, bundle_path, prepare_windows_update,
        prune_staging, release_version, verify_checksum,
    };
    use crate::{
        settings_window::{SettingsPage, SettingsView},
        workspace::tests::init_test_app,
    };

    const INSTALLER: &str = "Ryft-9.9.0-windows-x86_64-setup.exe";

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

    #[test]
    fn checksums_must_match() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("setup.exe");
        std::fs::write(&file, "abc").unwrap();
        assert_eq!(
            verify_checksum(
                &file,
                "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad  setup.exe"
            ),
            Ok(())
        );
        assert_eq!(
            verify_checksum(&file, &"0".repeat(64)),
            Err("The downloaded installer doesn't match its checksum.".to_string())
        );
        assert_eq!(
            verify_checksum(&file, "oops"),
            Err("The release has no valid checksum for the installer.".to_string())
        );
    }

    fn installer_server(checksum: String) -> MockServer {
        MockServer::start(move |request, _| match request.path.as_str() {
            "/setup.exe" => reply(200, "installer bytes"),
            "/setup.exe.sha256" => reply(200, &format!("{checksum}  {INSTALLER}")),
            _ => reply(404, ""),
        })
        .unwrap()
    }

    #[test]
    fn windows_installers_are_downloaded_and_verified() {
        let directory = tempfile::tempdir().unwrap();
        let staged = directory.path().join("9.9.0");
        let checksum: String = Sha256::digest(b"installer bytes")
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let server = installer_server(checksum);
        let mut progress = Vec::new();
        let installer = prepare_windows_update(
            &format!("{}/setup.exe", server.base()),
            &format!("{}/setup.exe.sha256", server.base()),
            &staged,
            INSTALLER,
            |fraction| progress.push(fraction),
        )
        .unwrap();
        assert_eq!(installer, staged.join(INSTALLER));
        assert_eq!(
            std::fs::read_to_string(&installer).unwrap(),
            "installer bytes"
        );
        assert_eq!(progress.last(), Some(&1.0));

        let corrupt = installer_server("0".repeat(64));
        assert_eq!(
            prepare_windows_update(
                &format!("{}/setup.exe", corrupt.base()),
                &format!("{}/setup.exe.sha256", corrupt.base()),
                &staged,
                INSTALLER,
                |_| {},
            ),
            Err("The downloaded installer doesn't match its checksum.".to_string())
        );
        assert!(!staged.join(INSTALLER).exists());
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
}
