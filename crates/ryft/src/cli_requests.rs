//! Answers the `ryft` command line in the app: reads, and commits and pushes
//! that run through the repository's tab like the same action in the window.
//! Changes requested by coding agents wait for the user's approval, unless
//! the user turned on Allow without asking.

use std::{
    cell::RefCell,
    collections::HashSet,
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    checkbox::Checkbox,
    dialog::{DialogAction, DialogClose, DialogFooter},
    v_flex,
};
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, AsyncApp, Entity, Global, InteractiveElement as _,
    ParentElement as _, StatefulInteractiveElement as _, Styled as _, Subscription, Task, div,
    prelude::FluentBuilder as _, px,
};
use ryft_config::{Profile, SigningFormat};
use ryft_git::{CommandErrorKind, HeadState, Oid, Operation, RepoLocation, StatusEntry};

use crate::{
    ResultExt as _,
    cli::{
        Approval, Call, Caller, CliServer, CommitResult, ErrorCode, Failure, Incoming, OpenResult,
        ProfileEntry, ProfileInfo, ProfilesResult, PushResult, RepoStatus, Response, StatusResult,
    },
    cli_profile::{self, ProfileReason, RepositorySignals},
    repository::{OperationError, Repository, RepositoryEvent, short_sha},
    workspace::{AppServices, Workspace},
};

/// How long an approval dialog waits, like a credential prompt.
const APPROVAL_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// How long a push waits for a tab opened for it to read the repository.
const LOAD_TIMEOUT: Duration = Duration::from_secs(60);
/// Commits a push dialog lists.
const LISTED_COMMITS: usize = 10;
/// How long a Ryft started in the background for the command waits for
/// another request before quitting, unless the user opened its window.
const BACKGROUND_IDLE: Duration = Duration::from_secs(10 * 60);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Action {
    Commit,
    Push,
}

/// What the user allowed an agent to do without asking: switching profiles
/// or naming another agent asks again.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Trust {
    /// The agent's name, lowercased.
    pub agent: String,
    pub workdir: PathBuf,
    pub action: Action,
    pub profile_id: String,
}

/// Approvals the user gave until Ryft quits, and the lock that shows one
/// approval dialog at a time.
#[derive(Default)]
struct Session {
    trusted: HashSet<Trust>,
    approvals: Arc<smol::lock::Mutex<()>>,
    /// Requests being answered, and when the last one arrived.
    in_flight: usize,
    last_request: Option<Instant>,
}

impl Global for Session {}

struct Server {
    server: CliServer,
    _quit: Subscription,
}

impl Global for Server {}

/// Starts answering the command line and publishes the endpoint it finds
/// Ryft by.
pub fn start(cx: &mut App) {
    let directory = AppServices::global(cx).config.directory().to_path_buf();
    let Some((server, requests)) = CliServer::start(&directory).log_err() else {
        return;
    };
    let quit = cx.on_app_quit(|cx| {
        if let Some(server) = cx.try_global::<Server>() {
            server.server.remove_endpoint();
        }
        async {}
    });
    cx.set_global(Server {
        server,
        _quit: quit,
    });
    cx.spawn(async move |cx| {
        while let Ok(Incoming {
            caller,
            call,
            reply,
        }) = requests.recv().await
        {
            cx.update(|cx| {
                let answer = handle(caller, call, cx);
                cx.spawn(async move |_| {
                    reply.send(answer.await).await.ok();
                })
                .detach();
            });
        }
    })
    .detach();
}

/// The agent approvals remembered until Ryft quits, sorted for display.
pub(crate) fn trusted(cx: &App) -> Vec<Trust> {
    let mut trusted: Vec<Trust> = cx
        .try_global::<Session>()
        .map(|session| session.trusted.iter().cloned().collect())
        .unwrap_or_default();
    trusted.sort_by(|a, b| {
        (&a.agent, &a.workdir, a.action as u8).cmp(&(&b.agent, &b.workdir, b.action as u8))
    });
    trusted
}

pub(crate) fn revoke(trust: &Trust, cx: &mut App) {
    cx.default_global::<Session>().trusted.remove(trust);
}

pub(crate) fn forget_trusted(cx: &mut App) {
    cx.default_global::<Session>().trusted.clear();
}

/// Answers one command line request.
pub fn handle(caller: Caller, call: Call, cx: &mut App) -> Task<Response> {
    let session = cx.default_global::<Session>();
    session.in_flight += 1;
    session.last_request = Some(Instant::now());
    cx.spawn(async move |cx| {
        let response = match respond(caller, call, cx).await {
            Ok(result) => Response {
                ok: true,
                result: Some(result),
                error: None,
            },
            Err(failure) => Response::failure(failure),
        };
        cx.update(|cx| {
            let session = cx.default_global::<Session>();
            session.in_flight -= 1;
            session.last_request = Some(Instant::now());
        });
        response
    })
}

/// For a Ryft the command started in the background: quits once no request
/// came for a while, unless the user has used its window.
pub fn quit_when_unused(cx: &mut App) {
    let started = Instant::now();
    cx.spawn(async move |cx| {
        loop {
            cx.background_executor()
                .timer(Duration::from_secs(30))
                .await;
            let quit = cx.update(|cx| {
                let used = AppServices::global(cx).main_window.is_some_and(|window| {
                    window
                        .update(cx, |_, window, _| window.is_window_active())
                        .unwrap_or(false)
                });
                if used {
                    return None;
                }
                let session = cx.default_global::<Session>();
                let idle = session.last_request.unwrap_or(started).elapsed();
                Some(session.in_flight == 0 && idle > BACKGROUND_IDLE)
            });
            match quit {
                // The user opened the window: Ryft is theirs now.
                None => return,
                Some(true) => {
                    cx.update(|cx| cx.quit());
                    return;
                }
                Some(false) => {}
            }
        }
    })
    .detach();
}

async fn respond(caller: Caller, call: Call, cx: &AsyncApp) -> Result<serde_json::Value, Failure> {
    let value = match call {
        Call::Status { repo } => serde_json::to_value(status(repo, cx).await),
        Call::Profiles => serde_json::to_value(cx.update(profiles)),
        Call::Open { repo } => serde_json::to_value(open(repo, cx).await?),
        Call::Commit {
            repo,
            message,
            profile,
        } => serde_json::to_value(commit(&caller, repo, message, profile, cx).await?),
        Call::Push {
            repo,
            remote,
            branch,
            force_with_lease,
            profile,
        } => serde_json::to_value(
            push(&caller, repo, remote, branch, force_with_lease, profile, cx).await?,
        ),
    };
    value.map_err(|error| failed(error.to_string()))
}

fn failed(message: impl Into<String>) -> Failure {
    Failure::new(ErrorCode::Failed, message)
}

async fn background<T: Send + 'static>(
    cx: &AsyncApp,
    work: impl FnOnce() -> T + Send + 'static,
) -> T {
    cx.background_executor().spawn(async move { work() }).await
}

fn profile_info(profile: &Profile) -> ProfileInfo {
    ProfileInfo {
        name: profile.name.clone(),
        email: profile.author_email.clone(),
        signing: signing_format(profile).map(str::to_string),
    }
}

/// The format the profile signs commits with, when it does.
fn signing_format(profile: &Profile) -> Option<&'static str> {
    let signing = profile
        .signing
        .as_ref()
        .filter(|signing| signing.has_key() && signing.sign_commits)?;
    Some(match signing.format {
        SigningFormat::Ssh => "ssh",
        SigningFormat::OpenPgp => "openpgp",
    })
}

fn signing_line(profile: &Profile) -> String {
    match profile
        .signing
        .as_ref()
        .filter(|signing| signing.has_key() && signing.sign_commits)
    {
        Some(signing) => {
            let kind = match signing.format {
                SigningFormat::Ssh => "SSH key",
                SigningFormat::OpenPgp => "OpenPGP key",
            };
            format!("Signed with {kind} {}", signing.key.trim())
        }
        None => "Not signed".to_string(),
    }
}

fn profiles(cx: &mut App) -> ProfilesResult {
    let services = AppServices::global(cx);
    let active = services.active_profile().id.clone();
    ProfilesResult {
        profiles: services
            .profiles
            .profiles
            .iter()
            .map(|profile| ProfileEntry {
                name: profile.name.clone(),
                email: profile.author_email.clone(),
                active: profile.id == active,
            })
            .collect(),
    }
}

async fn status(repo: Option<PathBuf>, cx: &AsyncApp) -> StatusResult {
    let (agents_enabled, profile) = cx.update(|cx| {
        let services = AppServices::global(cx);
        (
            services.settings.allow_agents,
            profile_info(services.active_profile()),
        )
    });
    let repo_status = match repo {
        Some(path) => {
            let read = background(cx, move || {
                let location = ryft_git::discover_repository(&path).ok()?;
                let snapshot = ryft_git::load_snapshot(&location.workdir).ok()?;
                let status = ryft_git::load_status(&location.workdir).ok()?;
                let signals = RepositorySignals::read(&location.workdir);
                Some((location.workdir, snapshot, status, signals))
            })
            .await;
            read.map(|(workdir, snapshot, status, signals)| {
                let (profile, profile_reason) = cx.update(|cx| {
                    let services = AppServices::global(cx);
                    let (profile, reason) = cli_profile::suggest(
                        &services.profiles.profiles,
                        &services.state,
                        services.active_profile(),
                        &workdir,
                        &signals,
                    );
                    (profile_info(profile), reason)
                });
                let operation = cx.update(|cx| {
                    open_tab(&workdir, cx).and_then(|tab| {
                        tab.read(cx)
                            .operation()
                            .map(|running| running.label.to_string())
                    })
                });
                let upstream = snapshot.head_upstream();
                RepoStatus {
                    branch: snapshot.head_branch().map(str::to_string),
                    head: snapshot.head_oid().map(|oid| oid.to_string()),
                    upstream: upstream
                        .map(|upstream| format!("{}/{}", upstream.remote, upstream.branch)),
                    ahead: upstream.map_or(0, |upstream| upstream.ahead),
                    behind: upstream.map_or(0, |upstream| upstream.behind),
                    staged: status.staged.len(),
                    unstaged: status.unstaged.len(),
                    conflicted: status.conflicted.len(),
                    operation,
                    profile: Some(profile),
                    profile_reason: Some(profile_reason),
                    path: workdir,
                }
            })
        }
        None => None,
    };
    StatusResult {
        version: env!("CARGO_PKG_VERSION").to_string(),
        agents_enabled,
        profile,
        repo: repo_status,
    }
}

/// The open tab for `workdir`, if there is one.
fn open_tab(workdir: &Path, cx: &App) -> Option<Entity<Repository>> {
    let workspace = AppServices::global(cx).workspace.as_ref()?.upgrade()?;
    workspace.read(cx).tab_for(workdir, cx)
}

/// The main window and its workspace, once Ryft is set up and unlocked.
fn ready(cx: &App) -> Result<(AnyWindowHandle, Entity<Workspace>), Failure> {
    let services = AppServices::global(cx);
    let not_ready = |message: &str| Failure::new(ErrorCode::NotReady, message);
    if !services.state.onboarding_completed {
        return Err(not_ready("Finish setting up Ryft first."));
    }
    if crate::account::is_locked(cx) {
        return Err(not_ready("Sign in to Ryft first."));
    }
    if services.git.is_none() {
        return Err(not_ready(services.git_error.as_deref().unwrap_or(
            "Ryft is still looking for Git. Try again in a moment.",
        )));
    }
    match (
        services.main_window,
        services
            .workspace
            .as_ref()
            .and_then(|workspace| workspace.upgrade()),
    ) {
        (Some(window), Some(workspace)) => Ok((window, workspace)),
        _ => Err(not_ready("Ryft has no window open.")),
    }
}

async fn locate(path: PathBuf, cx: &AsyncApp) -> Result<RepoLocation, Failure> {
    let shown = path.display().to_string();
    background(cx, move || ryft_git::discover_repository(&path))
        .await
        .map_err(|_| {
            Failure::new(
                ErrorCode::NotARepository,
                format!("{shown} isn't in a Git repository."),
            )
        })
}

/// The tab for `location`, opened in the background when there isn't one.
fn tab(
    location: RepoLocation,
    window: AnyWindowHandle,
    workspace: &Entity<Workspace>,
    cx: &AsyncApp,
) -> Result<Entity<Repository>, Failure> {
    let workspace = workspace.clone();
    cx.update(|cx| {
        window.update(cx, |_, window, cx| {
            workspace.update(cx, |workspace, cx| {
                workspace.cli_repository(location, window, cx)
            })
        })
    })
    .map_err(|_| Failure::new(ErrorCode::NotReady, "Ryft's window closed."))
}

/// Shows the tab and asks for the user's attention without taking focus
/// from the app they are typing in.
fn show(
    repository: &Entity<Repository>,
    window: AnyWindowHandle,
    workspace: &Entity<Workspace>,
    focus: bool,
    cx: &AsyncApp,
) {
    let (repository, workspace) = (repository.clone(), workspace.clone());
    cx.update(|cx| {
        if focus {
            cx.activate(true);
        }
        window
            .update(cx, |_, window, cx| {
                window.activate_window();
                if !focus {
                    window.request_attention();
                }
                workspace.update(cx, |workspace, cx| {
                    workspace.show_repository(&repository, window, cx)
                });
            })
            .log_err();
    });
}

async fn open(repo: Option<PathBuf>, cx: &AsyncApp) -> Result<OpenResult, Failure> {
    // A second launch of Ryft lands here: come forward even while setup or
    // sign-in still shows.
    cx.update(|cx| {
        if let Some(window) = AppServices::global(cx).main_window {
            cx.activate(true);
            window
                .update(cx, |_, window, _| window.activate_window())
                .log_err();
        }
    });
    let (window, workspace) = cx.update(|cx| ready(cx))?;
    let Some(path) = repo else {
        cx.update(|cx| {
            cx.activate(true);
            window
                .update(cx, |_, window, _| window.activate_window())
                .log_err();
        });
        return Ok(OpenResult { opened: None });
    };
    let location = locate(path, cx).await?;
    let workdir = location.workdir.clone();
    let repository = tab(location, window, &workspace, cx)?;
    show(&repository, window, &workspace, true, cx);
    Ok(OpenResult {
        opened: Some(workdir),
    })
}

/// Agents need the setting; the first request without it asks to turn it on.
async fn allow(caller: &Caller, window: AnyWindowHandle, cx: &AsyncApp) -> Result<(), Failure> {
    let Caller::Agent { .. } = caller else {
        return Ok(());
    };
    if cx.update(|cx| AppServices::global(cx).settings.allow_agents) {
        return Ok(());
    }
    let who = caller.display_name();
    let approval = ApprovalDialog {
        title: "Allow coding agents to use Ryft?".to_string(),
        note: Some("The agent's name is what it reports.".into()),
        message: Some(format!(
            "{who} wants to commit and push with the ryft command. Agents ask you in Ryft before each change. You can turn agents off in Settings → Command Line."
        )),
        rows: Vec::new(),
        picker: None,
        list_title: None,
        list: Vec::new(),
        ok_label: "Allow",
        danger: false,
        trust_label: None,
    };
    match ask(approval, window, cx).await {
        Ok(_) => {
            cx.update(|cx| {
                AppServices::update_settings(cx, |settings| {
                    // Already on when the user allowed agents in Settings
                    // while the dialog was open.
                    if !settings.allow_agents {
                        settings.allow_agents = true;
                        // The dialog promised to ask before each change.
                        settings.auto_allow_agents = false;
                    }
                })
            });
            Ok(())
        }
        Err(failure) if failure.code == ErrorCode::Declined => Err(Failure::new(
            ErrorCode::Disabled,
            "Coding agents are turned off in Ryft (Settings → Command Line).",
        )),
        Err(failure) => Err(failure),
    }
}

fn trust_key(caller: &Caller, workdir: &Path, action: Action, profile: &Profile) -> Option<Trust> {
    let Caller::Agent { name } = caller else {
        return None;
    };
    Some(Trust {
        agent: name.trim().to_ascii_lowercase(),
        workdir: workdir.to_path_buf(),
        action,
        profile_id: profile.id.clone(),
    })
}

fn is_trusted(
    caller: &Caller,
    workdir: &Path,
    action: Action,
    profile: &Profile,
    cx: &App,
) -> bool {
    trust_key(caller, workdir, action, profile).is_some_and(|key| {
        cx.try_global::<Session>()
            .is_some_and(|session| session.trusted.contains(&key))
    })
}

/// The profiles to choose from and the one the repository belongs to.
struct ProfileChoice {
    profiles: Vec<Profile>,
    active_id: String,
    suggested: Profile,
    reason: ProfileReason,
    /// The repository belongs to `suggested`, even when `--profile` named it.
    certain: bool,
}

impl ProfileChoice {
    /// The user has to pick: nothing points at a profile and there are
    /// several.
    fn needs_choice(&self) -> bool {
        self.reason == ProfileReason::NoSignal
    }
}

/// Picks the profile for `workdir`; `requested` is a `--profile` name.
async fn choose_profile(
    caller: &Caller,
    requested: Option<String>,
    workdir: &Path,
    cx: &AsyncApp,
) -> Result<ProfileChoice, Failure> {
    let read = workdir.to_path_buf();
    let signals = background(cx, move || RepositorySignals::read(&read)).await;
    let choice = cx.update(|cx| {
        let services = AppServices::global(cx);
        let profiles = services.profiles.profiles.clone();
        let active = services.active_profile().clone();
        let (suggested, reason) =
            cli_profile::suggest(&profiles, &services.state, &active, workdir, &signals);
        let suggested = suggested.clone();
        // The repository's own email naming someone else outweighs every
        // sign but the user's choice.
        let contradicted = reason != ProfileReason::Remembered
            && signals.email.as_ref().is_some_and(|email| {
                !email
                    .trim()
                    .eq_ignore_ascii_case(suggested.author_email.trim())
            });
        let certain = reason.is_certain() && !contradicted;
        if let Some(name) = &requested {
            let profile = cli_profile::find_by_name(&profiles, name)
                .cloned()
                .ok_or_else(|| {
                    let names: Vec<&str> = profiles.iter().map(|p| p.name.as_str()).collect();
                    Failure::new(
                        ErrorCode::Usage,
                        format!(
                            "There's no profile named {name}. Profiles: {}.",
                            names.join(", ")
                        ),
                    )
                })?;
            return Ok(ProfileChoice {
                active_id: active.id.clone(),
                certain: certain && profile.id == suggested.id,
                suggested: profile,
                reason: ProfileReason::Requested,
                profiles,
            });
        }
        Ok(ProfileChoice {
            active_id: active.id.clone(),
            certain,
            suggested,
            reason,
            profiles,
        })
    })?;
    if matches!(caller, Caller::Terminal) && choice.needs_choice() {
        let names: Vec<&str> = choice.profiles.iter().map(|p| p.name.as_str()).collect();
        return Err(Failure::new(
            ErrorCode::ProfileRequired,
            format!(
                "Ryft can't tell which profile {} belongs to. Pass --profile with one of: {}. Choosing \"Always use\" in Ryft's approval dialog remembers it.",
                repository_name(workdir),
                names.join(", ")
            ),
        ));
    }
    Ok(choice)
}

/// Asks when needed and returns how the change was allowed and the profile
/// to run it with.
#[allow(clippy::too_many_arguments)]
async fn approve(
    caller: &Caller,
    workdir: &Path,
    action: Action,
    choice: ProfileChoice,
    always_ask: bool,
    dialog: ApprovalDialog,
    shown: (&Entity<Repository>, AnyWindowHandle, &Entity<Workspace>),
    cx: &AsyncApp,
) -> Result<(Approval, Profile), Failure> {
    let ask_terminal = cx.update(|cx| AppServices::global(cx).settings.ask_terminal_commands);
    let is_agent = matches!(caller, Caller::Agent { .. });
    if !always_ask && !is_agent && !ask_terminal {
        return Ok((Approval::Terminal, choice.suggested));
    }
    if !always_ask
        && is_agent
        && !choice.needs_choice()
        && cx.update(|cx| is_trusted(caller, workdir, action, &choice.suggested, cx))
    {
        return Ok((Approval::Trusted, choice.suggested));
    }
    let auto_allowed = cx.update(|cx| {
        let settings = &AppServices::global(cx).settings;
        settings.allow_agents && settings.auto_allow_agents
    });
    if !always_ask && is_agent && choice.certain && auto_allowed {
        return Ok((Approval::Trusted, choice.suggested));
    }
    let guard = cx.update(|cx| cx.default_global::<Session>().approvals.clone());
    let _turn = guard.lock().await;
    let (repository, window, workspace) = shown;
    show(repository, window, workspace, false, cx);
    let repository_name = repository_name(workdir);
    let answer = ask(
        ApprovalDialog {
            picker: Some(ProfilePicker {
                selected: (!choice.needs_choice()).then(|| choice.suggested.id.clone()),
                repository: repository_name,
                show_signing: action == Action::Commit,
                choice,
            }),
            ..dialog
        },
        window,
        cx,
    )
    .await?;
    let profile = answer
        .profile
        .ok_or_else(|| failed("No profile was chosen."))?;
    cx.update(|cx| {
        if answer.trust
            && let Some(key) = trust_key(caller, workdir, action, &profile)
        {
            cx.default_global::<Session>().trusted.insert(key);
        }
        if answer.remember {
            let (key, id) = (cli_profile::repository_key(workdir), profile.id.clone());
            AppServices::update_state(cx, |state| {
                state.repository_profiles.insert(key, id);
            });
        }
    });
    Ok((Approval::Dialog, profile))
}

fn repository_name(workdir: &Path) -> String {
    workdir
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| workdir.display().to_string())
}

fn busy(repository: &Entity<Repository>, cx: &AsyncApp) -> Result<(), Failure> {
    let running = cx.update(|cx| {
        repository
            .read(cx)
            .operation()
            .map(|running| running.label.to_string())
    });
    match running {
        Some(label) => Err(Failure::new(
            ErrorCode::Busy,
            format!("Ryft is busy with “{label}” in this repository. Try again when it finishes."),
        )),
        None => Ok(()),
    }
}

async fn commit(
    caller: &Caller,
    repo: PathBuf,
    message: String,
    requested_profile: Option<String>,
    cx: &AsyncApp,
) -> Result<CommitResult, Failure> {
    let (window, workspace) = cx.update(|cx| ready(cx))?;
    allow(caller, window, cx).await?;
    let location = locate(repo, cx).await?;
    let workdir = location.workdir.clone();
    let read_workdir = workdir.clone();
    let (stamp, status, branch) = background(cx, move || {
        let stamp = ryft_git::staged_ai_stamp(&read_workdir)?;
        let status = ryft_git::load_status(&read_workdir)?;
        let branch = ryft_git::load_snapshot(&read_workdir)?
            .head_branch()
            .map(str::to_string);
        Ok::<_, ryft_git::GitError>((stamp, status, branch))
    })
    .await
    .map_err(|error| failed(error.to_string()))?;
    if !status.conflicted.is_empty() {
        return Err(failed("Resolve the conflicts before committing."));
    }
    if status.staged.is_empty() {
        return Err(Failure::new(
            ErrorCode::NothingStaged,
            "Nothing is staged. Stage the changes to commit with git add first.",
        ));
    }
    // Before the tab opens, which adds the repository to the active
    // profile's tabs and would count as a sign it belongs there.
    let choice = choose_profile(caller, requested_profile, &workdir, cx).await?;
    let repository = tab(location, window, &workspace, cx)?;
    busy(&repository, cx)?;
    let reason = choice.reason;
    let is_agent = matches!(caller, Caller::Agent { .. });
    let name = repository_name(&workdir);
    let who = caller.display_name();
    let dialog = ApprovalDialog {
        title: if is_agent {
            format!("{who} wants to commit to {name}")
        } else {
            format!("Commit to {name} from the terminal?")
        },
        note: is_agent.then(|| "The agent's name is what it reports.".into()),
        message: Some(message.trim().to_string()),
        rows: vec![(
            "Branch",
            branch.clone().unwrap_or_else(|| "detached HEAD".into()),
        )],
        picker: None,
        list_title: Some(match status.staged.len() {
            1 => "1 staged file".to_string(),
            count => format!("{count} staged files"),
        }),
        list: status.staged.iter().map(describe_entry).collect(),
        ok_label: "Commit",
        danger: false,
        trust_label: is_agent
            .then(|| format!("Allow {who} to commit to {name} without asking until Ryft quits")),
    };
    let (approval, profile) = approve(
        caller,
        &workdir,
        Action::Commit,
        choice,
        false,
        dialog,
        (&repository, window, &workspace),
        cx,
    )
    .await?;
    let check_workdir = workdir.clone();
    let current = background(cx, move || ryft_git::staged_ai_stamp(&check_workdir))
        .await
        .map_err(|error| failed(error.to_string()))?;
    if current != stamp {
        return Err(Failure::new(
            ErrorCode::Changed,
            "The staged changes or HEAD changed after they were shown, so Ryft didn't commit. Ask again to review the new changes.",
        ));
    }
    busy(&repository, cx)?;
    run(
        &repository,
        &profile,
        Operation::Commit {
            message,
            amend: false,
        },
        cx,
    )
    .await?;
    let read_workdir = workdir.clone();
    let summary = background(cx, move || {
        let head = ryft_git::head_oid(&read_workdir)?
            .ok_or_else(|| ryft_git::GitError::Invalid("the commit has no HEAD".to_string()))?;
        let summary = ryft_git::load_commit_summaries(&read_workdir, &[head])?;
        summary
            .into_iter()
            .next()
            .ok_or_else(|| ryft_git::GitError::Invalid("the new commit is missing".into()))
    })
    .await
    .map_err(|error| failed(format!("Committed, but couldn't read the commit: {error}")))?;
    Ok(CommitResult {
        sha: summary.oid.to_string(),
        branch,
        author: format!("{} <{}>", summary.author_name, summary.author_email),
        profile: profile.name.clone(),
        profile_reason: if approval == Approval::Dialog {
            None
        } else {
            Some(reason)
        },
        signature: summary
            .signed
            .then(|| signing_format(&profile).unwrap_or("unknown").to_string()),
        approval,
    })
}

fn describe_entry(entry: &StatusEntry) -> String {
    match &entry.old_path {
        Some(old) => format!("{}  {old} → {}", entry.kind.letter(), entry.path),
        None => format!("{}  {}", entry.kind.letter(), entry.path),
    }
}

struct PushPlan {
    branch: String,
    local: Oid,
    remote: String,
    remote_branch: String,
    remote_tip: Option<Oid>,
    set_upstream: bool,
    /// Commits the remote branch lacks, newest first, up to one more than
    /// are listed.
    commits: Vec<ryft_git::CommitSummary>,
    /// Commits a force push removes from the remote branch.
    lost: Vec<ryft_git::CommitSummary>,
}

fn plan_push(
    workdir: &Path,
    remote: Option<String>,
    branch: Option<String>,
    force: bool,
) -> Result<PushPlan, Failure> {
    let git = |error: ryft_git::GitError| failed(error.to_string());
    let snapshot = ryft_git::load_snapshot(workdir).map_err(git)?;
    let branch = match (branch, &snapshot.head) {
        (Some(branch), _) => branch,
        (None, HeadState::Branch { name, .. }) => name.clone(),
        (None, HeadState::Unborn { .. }) => return Err(failed("Commit something before pushing.")),
        (None, HeadState::Detached { .. }) => return Err(failed("Check out a branch to push it.")),
    };
    let local = snapshot
        .local_branch(&branch)
        .ok_or_else(|| failed(format!("There's no local branch named {branch}.")))?;
    let upstream = local.upstream.as_ref();
    let (remote, remote_branch, set_upstream) = match (remote, upstream) {
        (Some(remote), Some(upstream)) if upstream.remote == remote => {
            (remote, upstream.branch.clone(), false)
        }
        (Some(remote), upstream) => {
            if snapshot.remote_url(&remote).is_none() {
                return Err(failed(format!("There's no remote named {remote}.")));
            }
            (remote, branch.clone(), upstream.is_none())
        }
        (None, Some(upstream)) => (upstream.remote.clone(), upstream.branch.clone(), false),
        (None, None) => {
            let remote = match snapshot.remotes.as_slice() {
                [] => {
                    return Err(failed(
                        "No remote is configured. Add one in Repository Settings.",
                    ));
                }
                [only] => only.name.clone(),
                remotes => match remotes.iter().find(|remote| remote.name == "origin") {
                    Some(origin) => origin.name.clone(),
                    None => {
                        return Err(failed(format!(
                            "{branch} has no upstream and there are several remotes. Pass --remote."
                        )));
                    }
                },
            };
            (remote, branch.clone(), true)
        }
    };
    let remote_tip = snapshot
        .remote_branches
        .iter()
        .find(|tracking| tracking.remote == remote && tracking.name == remote_branch)
        .map(|tracking| tracking.oid);
    if force && remote_tip.is_none() {
        return Err(failed(format!(
            "{remote}/{remote_branch} isn't known here, so there's nothing to replace. Push without --force-with-lease."
        )));
    }
    let commits = match remote_tip {
        Some(tip) => ryft_git::force_push_preview(workdir, tip, local.oid).map_err(git)?,
        None => ryft_git::load_commit_summaries(workdir, &[local.oid]).map_err(git)?,
    };
    let lost = match (force, remote_tip) {
        (true, Some(tip)) => ryft_git::force_push_preview(workdir, local.oid, tip).map_err(git)?,
        _ => Vec::new(),
    };
    Ok(PushPlan {
        local: local.oid,
        branch,
        remote,
        remote_branch,
        remote_tip,
        set_upstream,
        commits,
        lost,
    })
}

/// `mark_unsigned` when the profile signs, so an unsigned commit stands out.
fn describe_commit(commit: &ryft_git::CommitSummary, mark_unsigned: bool) -> String {
    let signed = if mark_unsigned && !commit.signed {
        " · not signed"
    } else {
        ""
    };
    format!(
        "{}  {} — {}{signed}",
        short_sha(commit.oid),
        commit.summary,
        commit.author_name
    )
}

async fn push(
    caller: &Caller,
    repo: PathBuf,
    remote: Option<String>,
    branch: Option<String>,
    force: bool,
    requested_profile: Option<String>,
    cx: &AsyncApp,
) -> Result<PushResult, Failure> {
    let (window, workspace) = cx.update(|cx| ready(cx))?;
    allow(caller, window, cx).await?;
    let location = locate(repo, cx).await?;
    let workdir = location.workdir.clone();
    let plan_workdir = workdir.clone();
    let plan = background(cx, move || plan_push(&plan_workdir, remote, branch, force)).await?;
    let result = |approval: Option<Approval>, profile: &Profile, up_to_date: bool| PushResult {
        remote: plan.remote.clone(),
        branch: plan.branch.clone(),
        remote_branch: plan.remote_branch.clone(),
        pushed: plan.local.to_string(),
        commits: (plan.remote_tip.is_some() && plan.commits.len() <= LISTED_COMMITS)
            .then_some(if up_to_date { 0 } else { plan.commits.len() }),
        set_upstream: plan.set_upstream,
        forced: force,
        up_to_date,
        profile: profile.name.clone(),
        approval,
    };
    if !force && plan.remote_tip == Some(plan.local) {
        let active = cx.update(|cx| AppServices::global(cx).active_profile().clone());
        return Ok(result(None, &active, true));
    }
    let choice = choose_profile(caller, requested_profile, &workdir, cx).await?;
    let repository = tab(location, window, &workspace, cx)?;
    // The push answers the remote's prompts with the profile's accounts,
    // which the tab finds through its remotes.
    let started = Instant::now();
    while cx.update(|cx| repository.read(cx).snapshot().is_none()) {
        if started.elapsed() > LOAD_TIMEOUT {
            return Err(failed("Ryft couldn't read the repository in time."));
        }
        cx.background_executor()
            .timer(Duration::from_millis(100))
            .await;
    }
    busy(&repository, cx)?;
    let target = format!("{}/{}", plan.remote, plan.remote_branch);
    let name = repository_name(&workdir);
    let who = caller.display_name();
    let count = match (plan.remote_tip, plan.commits.len()) {
        (None, _) => "a new branch".to_string(),
        (Some(_), count) if count > LISTED_COMMITS => {
            format!("more than {LISTED_COMMITS} commits")
        }
        (Some(_), 1) => "1 commit".to_string(),
        (Some(_), count) => format!("{count} commits"),
    };
    let title = match (caller, force) {
        (Caller::Terminal, true) => format!("Force push {} to {target}?", plan.branch),
        (Caller::Terminal, false) => format!("Push {count} to {target} from the terminal?"),
        (_, true) => format!("{who} wants to force push {} to {target}", plan.branch),
        _ => format!("{who} wants to push {count} to {target}"),
    };
    let mut rows = vec![
        ("Repository", name.clone()),
        ("Branch", plan.branch.clone()),
    ];
    if plan.set_upstream {
        rows.push(("Upstream", format!("Sets {target} as the upstream")));
    }
    let signs = signing_format(&choice.suggested).is_some();
    let unsigned = signs && plan.commits.iter().any(|commit| !commit.signed);
    let message = if force {
        Some(match plan.lost.len() {
            0 => format!("{target} keeps all of its commits."),
            count if count > LISTED_COMMITS => {
                format!("{target} loses more than {LISTED_COMMITS} commits.")
            }
            1 => format!(
                "{target} loses 1 commit: {}",
                describe_commit(&plan.lost[0], false)
            ),
            count => format!("{target} loses {count} commits."),
        })
    } else if unsigned {
        Some("Some of these commits aren't signed.".to_string())
    } else {
        None
    };
    let dialog = ApprovalDialog {
        title,
        note: matches!(caller, Caller::Agent { .. })
            .then(|| "The agent's name is what it reports.".to_string()),
        message,
        rows,
        picker: None,
        list_title: Some(if plan.remote_tip.is_some() {
            "Commits to push".to_string()
        } else {
            "Newest commit".to_string()
        }),
        list: plan
            .commits
            .iter()
            .take(LISTED_COMMITS)
            .map(|commit| describe_commit(commit, signs))
            .collect(),
        ok_label: if force { "Force Push" } else { "Push" },
        danger: force,
        trust_label: (!force && matches!(caller, Caller::Agent { .. }))
            .then(|| format!("Allow {who} to push {name} without asking until Ryft quits")),
    };
    let (approval, profile) = approve(
        caller,
        &workdir,
        Action::Push,
        choice,
        force,
        dialog,
        (&repository, window, &workspace),
        cx,
    )
    .await?;
    let check_workdir = workdir.clone();
    let (branch, remote, remote_branch) = (
        plan.branch.clone(),
        plan.remote.clone(),
        plan.remote_branch.clone(),
    );
    let unchanged = background(cx, move || {
        let snapshot = ryft_git::load_snapshot(&check_workdir).ok()?;
        let local = snapshot.local_branch(&branch)?.oid;
        let tip = snapshot
            .remote_branches
            .iter()
            .find(|tracking| tracking.remote == remote && tracking.name == remote_branch)
            .map(|tracking| tracking.oid);
        Some((local, tip))
    })
    .await;
    if unchanged != Some((plan.local, plan.remote_tip)) {
        return Err(Failure::new(
            ErrorCode::Changed,
            format!(
                "{} or {target} changed after the push was shown, so Ryft didn't push. Ask again to review it.",
                plan.branch
            ),
        ));
    }
    busy(&repository, cx)?;
    let operation = match plan.remote_tip {
        Some(expected_remote) if force => Operation::PushWithLease {
            remote: plan.remote.clone(),
            local_branch: plan.branch.clone(),
            remote_branch: plan.remote_branch.clone(),
            expected_local: plan.local,
            expected_remote,
        },
        _ => Operation::Push {
            remote: plan.remote.clone(),
            local_branch: plan.branch.clone(),
            remote_branch: plan.remote_branch.clone(),
            set_upstream: plan.set_upstream,
            expected_local: Some(plan.local),
        },
    };
    run(&repository, &profile, operation, cx).await?;
    Ok(result(Some(approval), &profile, false))
}

fn failure_from(error: &OperationError) -> Failure {
    let code = match error.kind {
        Some(CommandErrorKind::Rejected | CommandErrorKind::Diverged) => ErrorCode::Rejected,
        _ => ErrorCode::Failed,
    };
    let message = match error.kind {
        // The profile name only matters for sign-in and signing failures.
        Some(CommandErrorKind::HashMismatch | CommandErrorKind::UnrelatedHistories) => {
            crate::workspace::failure_message(error, "")
        }
        _ if code == ErrorCode::Rejected => {
            format!("{} Pull first, then push again.", error.summary.trim_end())
        }
        _ => error.summary.clone(),
    };
    Failure {
        code,
        message,
        details: Some(error.details.clone()).filter(|details| !details.trim().is_empty()),
    }
}

/// Runs `operation` in the tab, interactively so a passphrase or sign-in
/// prompt opens in Ryft instead of leaving the caller waiting, and reports
/// how it ended.
async fn run(
    repository: &Entity<Repository>,
    profile: &Profile,
    operation: Operation,
    cx: &AsyncApp,
) -> Result<(), Failure> {
    let error: Rc<RefCell<Option<Failure>>> = Rc::default();
    let (sender, receiver) = smol::channel::bounded(1);
    let (_subscription, running) = cx.update(|cx| {
        let seen = error.clone();
        let subscription = cx.subscribe(repository, move |_, event: &RepositoryEvent, _| {
            let failure = match event {
                RepositoryEvent::OperationFailed { error, .. } => failure_from(error),
                RepositoryEvent::Warning(message) => failed(message.to_string()),
                _ => return,
            };
            seen.borrow_mut().get_or_insert(failure);
        });
        let running = repository.update(cx, |repository, cx| {
            if let Some(running) = repository.operation() {
                return Some(running.label.to_string());
            }
            repository.run_as_then(profile.clone(), operation, cx, move |_, succeeded, _| {
                sender.try_send(succeeded).ok();
            });
            None
        });
        (subscription, running)
    });
    if let Some(label) = running {
        return Err(Failure::new(
            ErrorCode::Busy,
            format!("Ryft is busy with “{label}” in this repository."),
        ));
    }
    match receiver.recv().await {
        Ok(true) => Ok(()),
        Ok(false) => Err(error
            .borrow_mut()
            .take()
            .unwrap_or_else(|| failed("The operation failed. Ryft shows the details."))),
        Err(_) => Err(failed(
            "Ryft closed the repository before the operation finished.",
        )),
    }
}

struct ApprovalDialog {
    title: String,
    /// A muted line under the title.
    note: Option<String>,
    /// The commit message, or a warning about the change.
    message: Option<String>,
    rows: Vec<(&'static str, String)>,
    /// The profile the change runs with, which the user may change.
    picker: Option<ProfilePicker>,
    list_title: Option<String>,
    list: Vec<String>,
    ok_label: &'static str,
    danger: bool,
    /// The label of the "don't ask again until Ryft quits" checkbox.
    trust_label: Option<String>,
}

struct ProfilePicker {
    choice: ProfileChoice,
    /// The preselected profile's id; `None` makes the user pick one.
    selected: Option<String>,
    repository: String,
    show_signing: bool,
}

/// What the user approved.
struct Answer {
    /// Stop asking this agent until Ryft quits.
    trust: bool,
    profile: Option<Profile>,
    /// Always use the profile for this repository.
    remember: bool,
}

#[derive(Clone)]
struct DialogState {
    trust: bool,
    profile: Option<String>,
    remember: bool,
}

struct Responder(Rc<RefCell<Option<smol::channel::Sender<Answer>>>>);

impl Responder {
    fn send(&self, answer: Option<Answer>) {
        if let Some(sender) = self.0.borrow_mut().take()
            && let Some(answer) = answer
        {
            sender.try_send(answer).ok();
        }
    }
}

/// The profile rows: a choice when there are several profiles, the
/// identity and signing of the chosen one, and a warning when it isn't the
/// one active in Ryft.
fn picker_rows(
    picker: &ProfilePicker,
    state: &Entity<DialogState>,
    cx: &App,
) -> gpui_kit::AnyElement {
    use gpui_kit::IntoElement as _;
    let theme = cx.theme();
    let muted = theme.muted_foreground;
    let current = state.read(cx).clone();
    let choice = &picker.choice;
    let selected = current
        .profile
        .as_ref()
        .and_then(|id| choice.profiles.iter().find(|profile| &profile.id == id));
    let row = |label: &'static str, value: gpui_kit::AnyElement| {
        gpui_kit::component::h_flex()
            .gap_2()
            .text_sm()
            .child(div().w(px(90.)).flex_none().text_color(muted).child(label))
            .child(div().flex_1().child(value))
    };
    let mut column = v_flex().gap_3();
    if choice.profiles.len() > 1 {
        let buttons = gpui_kit::component::h_flex().gap_1().flex_wrap().children(
            choice.profiles.iter().enumerate().map(|(ix, profile)| {
                let is_selected = selected.is_some_and(|selected| selected.id == profile.id);
                let button = Button::new(("cli-profile", ix))
                    .small()
                    .label(profile.name.clone());
                let button = if is_selected {
                    button.primary()
                } else {
                    button.outline()
                };
                let (state, id) = (state.clone(), profile.id.clone());
                button.on_click(move |_, _, cx| {
                    state.update(cx, |state, cx| {
                        state.profile = Some(id.clone());
                        cx.notify();
                    })
                })
            }),
        );
        column = column.child(row("Profile", buttons.into_any_element()));
    }
    if let Some(profile) = selected {
        column = column.child(row(
            "Author",
            format!("{} <{}>", profile.author_name, profile.author_email).into_any_element(),
        ));
        if picker.show_signing {
            column = column.child(row("Signing", signing_line(profile).into_any_element()));
        }
    }
    let note = if choice.needs_choice() && choice.profiles.len() > 1 {
        Some(format!(
            "Ryft can't tell which profile {} belongs to. Choose one.",
            picker.repository
        ))
    } else if let Some(profile) = selected.filter(|profile| profile.id != choice.active_id) {
        let active = choice
            .profiles
            .iter()
            .find(|candidate| candidate.id == choice.active_id)
            .map_or("another profile", |active| active.name.as_str());
        let why = if profile.id == choice.suggested.id {
            format!(" ({})", choice.reason.describe())
        } else {
            String::new()
        };
        Some(format!(
            "This runs as {}{why}, while Ryft's window uses {active}. Ryft doesn't switch profiles for it.",
            profile.name
        ))
    } else {
        None
    };
    if let Some(note) = note {
        column = column.child(
            div()
                .id("cli-profile-warning")
                .p_2()
                .rounded_md()
                .border_1()
                .border_color(theme.warning)
                .text_sm()
                .whitespace_normal()
                .child(note),
        );
    }
    if choice.profiles.len() > 1
        && let Some(profile) = selected
        && choice.reason != ProfileReason::Remembered
    {
        let toggle = state.clone();
        column = column.child(
            Checkbox::new("cli-profile-remember")
                .label(format!(
                    "Always use {} for {}",
                    profile.name, picker.repository
                ))
                .checked(current.remember)
                .on_change(move |checked: &bool, _, cx| {
                    let checked = *checked;
                    toggle.update(cx, |state, cx| {
                        state.remember = checked;
                        cx.notify();
                    });
                }),
        );
    }
    column.into_any_element()
}

/// Opens the approval dialog and waits for the user.
async fn ask(
    dialog: ApprovalDialog,
    window: AnyWindowHandle,
    cx: &AsyncApp,
) -> Result<Answer, Failure> {
    let (sender, receiver) = smol::channel::bounded::<Answer>(1);
    let responder = Rc::new(Responder(Rc::new(RefCell::new(Some(sender)))));
    let initial = DialogState {
        trust: false,
        profile: dialog
            .picker
            .as_ref()
            .and_then(|picker| picker.selected.clone()),
        remember: false,
    };
    let dialog = Rc::new(dialog);
    let opened = cx.update(|cx| {
        window.update(cx, |_, window, cx| {
            let state = cx.new(|_| initial);
            window.open_dialog(cx, move |modal, _, cx| {
                let content = dialog.clone();
                let current = state.read(cx).clone();
                let trusted = current.trust;
                let chosen = content.picker.is_none() || current.profile.is_some();
                let toggle = state.clone();
                let ok_state = state.clone();
                let ok_content = content.clone();
                let (ok, cancel, close) = (responder.clone(), responder.clone(), responder.clone());
                let theme = cx.theme();
                let muted = theme.muted_foreground;
                let mono = theme.mono_font_family.clone();
                let border = theme.border;
                let ok_button = Button::new("cli-approve")
                    .label(content.ok_label)
                    .disabled(!chosen);
                let ok_button = if content.danger {
                    ok_button.danger()
                } else {
                    ok_button.primary()
                };
                modal
                    .title(content.title.clone())
                    .w(px(560.))
                    .child(
                        v_flex()
                            .id("cli-approval")
                            .gap_3()
                            .when_some(content.note.clone(), |this, note| {
                                this.child(div().text_xs().text_color(muted).child(note))
                            })
                            .when_some(content.message.clone(), |this, message| {
                                this.child(
                                    div()
                                        .id("cli-approval-message")
                                        .p_2()
                                        .rounded_md()
                                        .border_1()
                                        .border_color(border)
                                        .text_sm()
                                        .max_h(px(160.))
                                        .overflow_y_scroll()
                                        .whitespace_normal()
                                        .child(message),
                                )
                            })
                            .children(content.rows.iter().map(|(label, value)| {
                                gpui_kit::component::h_flex()
                                    .gap_2()
                                    .text_sm()
                                    .child(div().w(px(90.)).text_color(muted).child(*label))
                                    .child(div().flex_1().child(value.clone()))
                            }))
                            .when_some(content.picker.as_ref(), |this, picker| {
                                this.child(picker_rows(picker, &state, cx))
                            })
                            .when_some(content.list_title.clone(), |this, title| {
                                this.child(
                                    v_flex()
                                        .gap_1()
                                        .child(div().text_xs().text_color(muted).child(title))
                                        .child(
                                            v_flex()
                                                .id("cli-approval-list")
                                                .max_h(px(180.))
                                                .overflow_y_scroll()
                                                .text_xs()
                                                .font_family(mono.clone())
                                                .children(
                                                    content
                                                        .list
                                                        .iter()
                                                        .map(|line| div().child(line.clone())),
                                                ),
                                        ),
                                )
                            })
                            .when_some(content.trust_label.clone(), |this, label| {
                                this.child(
                                    Checkbox::new("cli-approval-trust")
                                        .label(label)
                                        .checked(trusted)
                                        .on_change(move |checked: &bool, _, cx| {
                                            let checked = *checked;
                                            toggle.update(cx, |state, cx| {
                                                state.trust = checked;
                                                cx.notify();
                                            });
                                        }),
                                )
                            }),
                    )
                    .footer(
                        DialogFooter::new()
                            .child(
                                DialogClose::new()
                                    .child(Button::new("cli-decline").outline().label("Decline")),
                            )
                            .child(DialogAction::new().child(ok_button)),
                    )
                    .on_ok(move |_, _, cx| {
                        let current = ok_state.read(cx).clone();
                        let profile = match &ok_content.picker {
                            Some(picker) => match current.profile.as_ref().and_then(|id| {
                                picker
                                    .choice
                                    .profiles
                                    .iter()
                                    .find(|profile| &profile.id == id)
                            }) {
                                Some(profile) => Some(profile.clone()),
                                None => return false,
                            },
                            None => None,
                        };
                        ok.send(Some(Answer {
                            trust: current.trust,
                            profile,
                            remember: current.remember,
                        }));
                        true
                    })
                    .on_cancel(move |_, _, _| {
                        cancel.send(None);
                        true
                    })
                    .on_close(move |_, _, _| close.send(None))
            });
        })
    });
    if opened.is_err() {
        return Err(Failure::new(ErrorCode::NotReady, "Ryft's window closed."));
    }
    let timeout = cx.background_executor().timer(APPROVAL_TIMEOUT);
    let answer = smol::future::or(async { Some(receiver.recv().await) }, async {
        timeout.await;
        None
    })
    .await;
    match answer {
        Some(Ok(answer)) => Ok(answer),
        Some(Err(_)) => Err(Failure::new(ErrorCode::Declined, "Declined in Ryft.")),
        None => {
            cx.update(|cx| {
                window
                    .update(cx, |_, window, cx| window.close_dialog(cx))
                    .log_err();
            });
            Err(Failure::new(
                ErrorCode::Timeout,
                "Nobody answered in Ryft within 10 minutes.",
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use gpui_kit::{
        AnyWindowHandle, AppContext as _, Entity, TestAppContext,
        test::{TestAppContextExt as _, TestWindowExt as _},
    };
    use ryft_git::test_support::TestRepo;

    use super::handle as answer_call;
    use crate::{
        cli::{Approval, Call, Caller, CommitResult, ErrorCode, PushResult, Response},
        workspace::{
            AppServices, Workspace,
            tests::{PROFILE_EMAIL, PROFILE_NAME, init_test_app, open_workspace},
        },
    };

    const TIMEOUT: Duration = Duration::from_secs(30);

    fn agent(name: &str) -> Caller {
        Caller::Agent { name: name.into() }
    }

    fn commit_call(repo: &TestRepo, message: &str) -> Call {
        Call::Commit {
            repo: repo.workdir().to_path_buf(),
            message: message.into(),
            profile: None,
        }
    }

    /// A repository with `a.txt` staged, open in Ryft with agents allowed.
    async fn open_staged(
        cx: &mut TestAppContext,
    ) -> (
        tempfile::TempDir,
        TestRepo,
        AnyWindowHandle,
        Entity<Workspace>,
    ) {
        cx.executor().allow_parking();
        let config_dir = tempfile::tempdir().unwrap();
        cx.update(|cx| {
            cx.set_reduce_motion(true);
            init_test_app(config_dir.path(), cx);
            AppServices::update_settings(cx, |settings| settings.allow_agents = true);
        });
        let repo = TestRepo::new().unwrap();
        repo.write("a.txt", "one\n").unwrap();
        repo.commit_all("Initial").unwrap();
        repo.write("a.txt", "one\ntwo\n").unwrap();
        repo.git(&["add", "a.txt"]).unwrap();
        let (handle, workspace) = open_workspace(&repo, cx);
        cx.update(|cx| cx.global_mut::<AppServices>().main_window = Some(handle));
        (config_dir, repo, handle, workspace)
    }

    async fn wait_for_dialog(handle: AnyWindowHandle, cx: &mut TestAppContext) {
        cx.wait_for(handle, TIMEOUT, |window, _| {
            window.try_find("cli-approve").is_some()
        })
        .await;
    }

    fn click(handle: AnyWindowHandle, id: impl Into<gpui_kit::ElementId>, cx: &mut TestAppContext) {
        let id = id.into();
        cx.update_window(handle, |_, window, cx| window.click(id, cx))
            .unwrap();
    }

    fn committed(response: Response) -> CommitResult {
        assert!(response.ok, "{:?}", response.error);
        serde_json::from_value(response.result.unwrap()).unwrap()
    }

    fn error_code(response: &Response) -> ErrorCode {
        response.error.as_ref().expect("an error").code
    }

    #[gpui_kit::test]
    async fn agent_commits_wait_for_approval_and_use_the_profile(cx: &mut TestAppContext) {
        let (_config, repo, window, _workspace) = open_staged(cx).await;
        let initial = repo.head().unwrap();

        let answer =
            cx.update(|cx| answer_call(agent("codex"), commit_call(&repo, "Add a line"), cx));
        wait_for_dialog(window, cx).await;
        assert_eq!(
            repo.head().unwrap(),
            initial,
            "nothing commits before approval"
        );
        click(window, "cli-approve", cx);
        let result = committed(answer.await);

        assert_eq!(result.approval, Approval::Dialog);
        assert_eq!(result.sha, repo.head().unwrap().to_string());
        assert_eq!(result.author, format!("{PROFILE_NAME} <{PROFILE_EMAIL}>"));
        assert_eq!(
            repo.git(&["log", "-1", "--format=%an <%ae>|%s"])
                .unwrap()
                .trim(),
            format!("{PROFILE_NAME} <{PROFILE_EMAIL}>|Add a line")
        );
    }

    #[gpui_kit::test]
    async fn declining_or_changing_the_index_commits_nothing(cx: &mut TestAppContext) {
        let (_config, repo, window, _workspace) = open_staged(cx).await;
        let initial = repo.head().unwrap();

        let answer = cx.update(|cx| answer_call(agent("codex"), commit_call(&repo, "Nope"), cx));
        wait_for_dialog(window, cx).await;
        click(window, "cli-decline", cx);
        assert_eq!(error_code(&answer.await), ErrorCode::Declined);
        assert_eq!(repo.head().unwrap(), initial);
        assert_eq!(
            repo.git(&["diff", "--cached", "--name-only"])
                .unwrap()
                .trim(),
            "a.txt"
        );

        // Approving what was shown doesn't commit what was staged since.
        let answer = cx.update(|cx| answer_call(agent("codex"), commit_call(&repo, "Sneaky"), cx));
        wait_for_dialog(window, cx).await;
        repo.write("b.txt", "unseen\n").unwrap();
        repo.git(&["add", "b.txt"]).unwrap();
        click(window, "cli-approve", cx);
        assert_eq!(error_code(&answer.await), ErrorCode::Changed);
        assert_eq!(repo.head().unwrap(), initial);
    }

    #[gpui_kit::test]
    async fn trust_covers_only_that_agent_and_terminal_commits_ask_nothing(
        cx: &mut TestAppContext,
    ) {
        let (_config, repo, window, _workspace) = open_staged(cx).await;

        let answer =
            cx.update(|cx| answer_call(agent("claude-code"), commit_call(&repo, "First"), cx));
        wait_for_dialog(window, cx).await;
        click(window, "cli-approval-trust", cx);
        click(window, "cli-approve", cx);
        assert_eq!(committed(answer.await).approval, Approval::Dialog);

        repo.write("a.txt", "one\ntwo\nthree\n").unwrap();
        repo.git(&["add", "a.txt"]).unwrap();
        let answer =
            cx.update(|cx| answer_call(agent("Claude-Code"), commit_call(&repo, "Second"), cx));
        assert_eq!(committed(answer.await).approval, Approval::Trusted);

        repo.write("a.txt", "four\n").unwrap();
        repo.git(&["add", "a.txt"]).unwrap();
        let answer = cx.update(|cx| answer_call(agent("codex"), commit_call(&repo, "Third"), cx));
        wait_for_dialog(window, cx).await;
        click(window, "cli-decline", cx);
        assert_eq!(error_code(&answer.await), ErrorCode::Declined);

        let answer =
            cx.update(|cx| answer_call(Caller::Terminal, commit_call(&repo, "Fourth"), cx));
        assert_eq!(committed(answer.await).approval, Approval::Terminal);
        assert_eq!(
            repo.git(&["log", "-3", "--format=%s"]).unwrap().trim(),
            "Fourth\nSecond\nFirst"
        );

        let answer = cx.update(|cx| answer_call(Caller::Terminal, commit_call(&repo, "Empty"), cx));
        assert_eq!(error_code(&answer.await), ErrorCode::NothingStaged);

        // Revoking asks the agent again; the setting asks the terminal too.
        repo.write("a.txt", "five\n").unwrap();
        repo.git(&["add", "a.txt"]).unwrap();
        cx.update(|cx| {
            for trust in super::trusted(cx) {
                super::revoke(&trust, cx);
            }
            AppServices::update_settings(cx, |settings| settings.ask_terminal_commands = true);
        });
        let answer =
            cx.update(|cx| answer_call(agent("claude-code"), commit_call(&repo, "Fifth"), cx));
        wait_for_dialog(window, cx).await;
        click(window, "cli-decline", cx);
        assert_eq!(error_code(&answer.await), ErrorCode::Declined);
        let answer = cx.update(|cx| answer_call(Caller::Terminal, commit_call(&repo, "Fifth"), cx));
        wait_for_dialog(window, cx).await;
        click(window, "cli-approve", cx);
        assert_eq!(committed(answer.await).approval, Approval::Dialog);
    }

    #[gpui_kit::test]
    async fn auto_allow_still_asks_for_force_pushes_and_unclear_profiles(cx: &mut TestAppContext) {
        let (_config, repo, window, _workspace) = open_staged(cx).await;
        let remote = repo.bare_remote().unwrap();
        cx.update(|cx| {
            AppServices::update_settings(cx, |settings| settings.auto_allow_agents = true)
        });
        let push = |force_with_lease| Call::Push {
            repo: repo.workdir().to_path_buf(),
            remote: None,
            branch: None,
            force_with_lease,
            profile: None,
        };

        let answer = cx.update(|cx| answer_call(agent("codex"), commit_call(&repo, "Auto"), cx));
        assert_eq!(committed(answer.await).approval, Approval::Trusted);
        let answer = cx.update(|cx| answer_call(agent("omp"), push(false), cx));
        let response = answer.await;
        assert!(response.ok, "{:?}", response.error);
        let result: PushResult = serde_json::from_value(response.result.unwrap()).unwrap();
        assert_eq!(result.approval, Some(Approval::Trusted));
        let pushed = remote.git(&["rev-parse", "main"]).unwrap();
        assert_eq!(pushed.trim(), result.pushed);

        // Replacing commits on the remote still needs the user.
        repo.git(&["commit", "--amend", "-m", "Rewritten"]).unwrap();
        let answer = cx.update(|cx| answer_call(agent("codex"), push(true), cx));
        wait_for_dialog(window, cx).await;
        click(window, "cli-decline", cx);
        assert_eq!(error_code(&answer.await), ErrorCode::Declined);
        assert_eq!(remote.git(&["rev-parse", "main"]).unwrap(), pushed);

        // So does a repository set up for someone else's email.
        repo.git(&["config", "user.email", "someone@else.example"])
            .unwrap();
        repo.write("a.txt", "three\n").unwrap();
        repo.git(&["add", "a.txt"]).unwrap();
        let answer = cx.update(|cx| answer_call(agent("codex"), commit_call(&repo, "Who"), cx));
        wait_for_dialog(window, cx).await;
        click(window, "cli-decline", cx);
        assert_eq!(error_code(&answer.await), ErrorCode::Declined);

        // And a repository nothing ties to one of several profiles.
        cx.update(|cx| {
            AppServices::update_profiles(cx, |profiles, _| {
                profiles.profiles.push(ryft_config::Profile {
                    id: "work".into(),
                    name: "Work".into(),
                    author_name: "Ada Work".into(),
                    author_email: "ada@work.example".into(),
                    ..ryft_config::Profile::default()
                })
            })
        });
        let other = TestRepo::new().unwrap();
        other.write("b.txt", "b\n").unwrap();
        other.git(&["add", "b.txt"]).unwrap();
        let active = cx.update(|cx| AppServices::global(cx).active_profile().name.clone());
        let commit_as = |profile: Option<&str>| Call::Commit {
            repo: other.workdir().to_path_buf(),
            message: "b".into(),
            profile: profile.map(str::to_string),
        };
        // The first request adds it to the active profile's tabs, and an
        // agent can name any profile; neither makes the next one certain.
        for profile in [None, None, Some("Work"), Some(active.as_str())] {
            let answer = cx.update(|cx| answer_call(agent("codex"), commit_as(profile), cx));
            wait_for_dialog(window, cx).await;
            click(window, "cli-decline", cx);
            assert_eq!(error_code(&answer.await), ErrorCode::Declined);
        }
        assert!(other.git(&["rev-parse", "--verify", "HEAD"]).is_err());

        // Once the repository points at a profile, only another one asks.
        other
            .git(&["config", "user.email", "ada@work.example"])
            .unwrap();
        let answer = cx.update(|cx| answer_call(agent("codex"), commit_as(Some(&active)), cx));
        wait_for_dialog(window, cx).await;
        click(window, "cli-decline", cx);
        assert_eq!(error_code(&answer.await), ErrorCode::Declined);
        let answer = cx.update(|cx| answer_call(agent("codex"), commit_as(Some("Work")), cx));
        let result = committed(answer.await);
        assert_eq!(result.approval, Approval::Trusted);
        assert_eq!(result.author, "Ada Work <ada@work.example>");
    }

    #[gpui_kit::test]
    async fn agents_ask_to_be_allowed_first(cx: &mut TestAppContext) {
        let (_config, repo, window, _workspace) = open_staged(cx).await;
        cx.update(|cx| {
            AppServices::update_settings(cx, |settings| {
                settings.allow_agents = false;
                // Left over in the file; allowing agents must not revive it.
                settings.auto_allow_agents = true;
            })
        });

        let answer = cx.update(|cx| answer_call(agent("codex"), commit_call(&repo, "Hi"), cx));
        wait_for_dialog(window, cx).await;
        click(window, "cli-decline", cx);
        assert_eq!(error_code(&answer.await), ErrorCode::Disabled);
        assert!(!cx.update(|cx| AppServices::global(cx).settings.allow_agents));

        let answer = cx.update(|cx| answer_call(agent("codex"), commit_call(&repo, "Hi"), cx));
        wait_for_dialog(window, cx).await;
        click(window, "cli-approve", cx);
        // Allowing goes straight on to the commit's own approval.
        cx.wait_for(window, TIMEOUT, |window, _| {
            window.try_find("cli-approval-trust").is_some()
        })
        .await;
        click(window, "cli-approve", cx);
        assert_eq!(committed(answer.await).approval, Approval::Dialog);
        assert!(cx.update(|cx| AppServices::global(cx).settings.allow_agents));
    }

    #[gpui_kit::test]
    async fn commits_use_the_profile_the_repository_belongs_to(cx: &mut TestAppContext) {
        let (_config, repo, window, _workspace) = open_staged(cx).await;
        cx.update(|cx| {
            AppServices::update_profiles(cx, |profiles, _| {
                profiles.profiles.push(ryft_config::Profile {
                    id: "work".into(),
                    name: "Work".into(),
                    author_name: "Ada Work".into(),
                    author_email: "ada@work.example".into(),
                    ..ryft_config::Profile::default()
                })
            })
        });
        let active = cx.update(|cx| AppServices::global(cx).active_profile().id.clone());
        repo.git(&["config", "user.email", "ada@work.example"])
            .unwrap();

        // The terminal follows the repository's email without asking.
        let answer = cx.update(|cx| answer_call(Caller::Terminal, commit_call(&repo, "One"), cx));
        let result = committed(answer.await);
        assert_eq!(result.author, "Ada Work <ada@work.example>");
        assert_eq!(
            result.profile_reason,
            Some(crate::cli_profile::ProfileReason::RepositoryEmail)
        );
        assert_eq!(
            cx.update(|cx| AppServices::global(cx).active_profile().id.clone()),
            active
        );

        // An agent's dialog preselects it.
        repo.write("a.txt", "again\n").unwrap();
        repo.git(&["add", "a.txt"]).unwrap();
        let answer = cx.update(|cx| answer_call(agent("codex"), commit_call(&repo, "Two"), cx));
        wait_for_dialog(window, cx).await;
        click(window, "cli-approve", cx);
        assert_eq!(
            committed(answer.await).author,
            "Ada Work <ada@work.example>"
        );

        // The user can pick the active one instead and have Ryft remember it.
        repo.write("a.txt", "third\n").unwrap();
        repo.git(&["add", "a.txt"]).unwrap();
        let answer = cx.update(|cx| answer_call(agent("codex"), commit_call(&repo, "Three"), cx));
        wait_for_dialog(window, cx).await;
        click(window, ("cli-profile", 0usize), cx);
        click(window, "cli-profile-remember", cx);
        click(window, "cli-approve", cx);
        let result = committed(answer.await);
        assert_eq!(result.author, format!("{PROFILE_NAME} <{PROFILE_EMAIL}>"));
        let remembered = cx.update(|cx| {
            AppServices::global(cx)
                .state
                .repository_profiles
                .get(&crate::cli_profile::repository_key(repo.workdir()))
                .cloned()
        });
        assert_eq!(remembered, Some(active));

        // A repository nothing points at needs --profile from the terminal.
        let other = TestRepo::new().unwrap();
        other.write("b.txt", "b\n").unwrap();
        other.git(&["add", "b.txt"]).unwrap();
        let answer = cx.update(|cx| answer_call(Caller::Terminal, commit_call(&other, "x"), cx));
        assert_eq!(error_code(&answer.await), ErrorCode::ProfileRequired);
        let call = Call::Commit {
            repo: other.workdir().to_path_buf(),
            message: "Initial".into(),
            profile: Some("work".into()),
        };
        let answer = cx.update(|cx| answer_call(Caller::Terminal, call, cx));
        assert_eq!(
            committed(answer.await).author,
            "Ada Work <ada@work.example>"
        );

        // An agent's dialog for such a repository won't commit until the user picks.
        let third = TestRepo::new().unwrap();
        third.write("c.txt", "c\n").unwrap();
        third.git(&["add", "c.txt"]).unwrap();
        let answer = cx.update(|cx| answer_call(agent("codex"), commit_call(&third, "c"), cx));
        wait_for_dialog(window, cx).await;
        click(window, "cli-approve", cx);
        cx.run_until_parked();
        assert!(third.git(&["rev-parse", "--verify", "HEAD"]).is_err());
        click(window, ("cli-profile", 1usize), cx);
        click(window, "cli-approve", cx);
        assert_eq!(
            committed(answer.await).author,
            "Ada Work <ada@work.example>"
        );
    }

    #[gpui_kit::test]
    async fn pushes_publish_the_approved_branch(cx: &mut TestAppContext) {
        let (_config, repo, window, _workspace) = open_staged(cx).await;
        let remote = repo.bare_remote().unwrap();
        let push = || Call::Push {
            repo: repo.workdir().to_path_buf(),
            remote: None,
            branch: None,
            force_with_lease: false,
            profile: None,
        };

        let answer = cx.update(|cx| answer_call(Caller::Terminal, push(), cx));
        let response = answer.await;
        assert!(response.ok, "{:?}", response.error);
        let result: PushResult = serde_json::from_value(response.result.unwrap()).unwrap();
        assert!(result.set_upstream);
        assert_eq!(
            (result.remote.as_str(), result.remote_branch.as_str()),
            ("origin", "main")
        );
        assert_eq!(
            remote.git(&["rev-parse", "main"]).unwrap().trim(),
            result.pushed
        );

        let tip = repo.commit_all("Second").unwrap();
        let answer = cx.update(|cx| answer_call(agent("codex"), push(), cx));
        wait_for_dialog(window, cx).await;
        click(window, "cli-approve", cx);
        let response = answer.await;
        let result: PushResult = serde_json::from_value(response.result.unwrap()).unwrap();
        assert_eq!(
            (result.commits, result.set_upstream, result.approval),
            (Some(1), false, Some(Approval::Dialog))
        );
        assert_eq!(
            remote.git(&["rev-parse", "main"]).unwrap().trim(),
            tip.to_string()
        );

        let answer = cx.update(|cx| answer_call(agent("codex"), push(), cx));
        let result: PushResult = serde_json::from_value(answer.await.result.unwrap()).unwrap();
        assert!(result.up_to_date);
    }
}
