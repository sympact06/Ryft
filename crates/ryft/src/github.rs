use std::{
    collections::HashMap,
    ffi::OsString,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IndexPath, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    dialog::{DialogClose, DialogFooter},
    h_flex,
    input::{Input, InputState},
    label::Label,
    list::{List, ListDelegate, ListItem, ListState},
    notification::Notification,
    spinner::Spinner,
    v_flex,
};
use gpui_kit::{
    AnyElement, App, AppContext as _, ClipboardItem, Context, Entity, EventEmitter,
    InteractiveElement as _, IntoElement, ParentElement as _, Pixels, Render, SharedString,
    Styled as _, Subscription, Task, Window, div, img, prelude::FluentBuilder as _, px,
};
use ryft_config::{
    ConfigError, GitHubAccount, HttpsAccount, Profile, SecretKey, SecretStore, TokenSource,
};
use ryft_git::{ChangeKind, ChangedFile, Oid};
use ryft_github::{
    CheckState, CommitChecks, CommitVerification, DeviceCode, DevicePoll, Endpoints, GitHubClient,
    GitHubError, Issue, Job, MergeMethod, NewPullRequest, NewReview, NewReviewComment, PullRequest,
    PullRequestFile, PullRequestStatus, RepoSlug, ReviewEvent, SIGN_IN_SCOPES, TokenGrant,
    WorkflowRun, poll_device_code, refresh_access_token, request_device_code,
};
use ryft_telemetry::{
    Event,
    event::{Outcome as TelemetryOutcome, SignInMethod},
};
use serde::{Deserialize, Serialize};

use crate::{
    ResultExt as _, keyed_id,
    repository::{Repository, Selection},
    theme::lane_color,
    workspace::AppServices,
};

/// Ryft's GitHub OAuth app; device flow needs only the public client id.
pub const CLIENT_ID: &str = "Ov23li9RYKggXBn0YVkN";
pub const HOST: &str = "github.com";
/// How often the shown tab checks whether its GitHub data is due.
const POLL_TICK: Duration = Duration::from_secs(10);
/// Workflow runs reload every tick while one runs, else this often.
const RUNS_IDLE_INTERVAL: Duration = Duration::from_secs(60);
/// Pull requests and issues change less often than runs, and pushes, the
/// Refresh command and opening the lists reload them in between.
const LISTS_INTERVAL: Duration = Duration::from_secs(180);
/// A tab shown again, or a list opened, reuses data fetched this recently.
const RECENT: Duration = Duration::from_secs(60);
/// Polls reuse data another tab of the same GitHub repository fetched this
/// recently: less than a tick, so a tab's own polling never skips a tick.
const POLL_REUSE: Duration = Duration::from_secs(5);
const TOKEN_SCOPES_URL: &str = "https://github.com/settings/tokens/new?scopes=repo,workflow,read:org,user:email,write:ssh_signing_key,write:gpg_key&description=Ryft";

type Shared<T> = Arc<Mutex<T>>;

#[derive(Default)]
pub struct PullDetail {
    pub status: Option<PullRequestStatus>,
    /// `(login, review state)` of each reviewer's latest decision.
    pub reviews: Vec<(String, String)>,
    pub files: Option<Arc<PullFiles>>,
    pub loading: bool,
}

/// The files of a pull request as of its head commit `head_sha`.
pub struct PullFiles {
    pub head_sha: String,
    pub files: Vec<PullRequestFile>,
    /// The same files in the shape the changed-file list shows.
    pub changed: Arc<Vec<ChangedFile>>,
}

impl PullFiles {
    fn new(head_sha: String, files: Vec<PullRequestFile>) -> PullFiles {
        let changed = files
            .iter()
            .map(|file| ChangedFile {
                path: file.filename.clone(),
                old_path: file.previous_filename.clone(),
                kind: match file.status.as_str() {
                    "added" => ChangeKind::Added,
                    "removed" => ChangeKind::Deleted,
                    "renamed" => ChangeKind::Renamed,
                    _ => ChangeKind::Modified,
                },
                additions: file.additions,
                deletions: file.deletions,
                binary: file.patch.is_none(),
            })
            .collect();
        PullFiles {
            head_sha,
            files,
            changed: Arc::new(changed),
        }
    }
}

/// The diff of one file of a pull request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PullPatch {
    Loading,
    /// GitHub shows no diff for binary and very large files.
    Missing,
    Text(String),
}

/// A git-style patch of `file`: GitHub's `patch` has only the hunks.
fn pull_file_patch_text(file: &PullRequestFile, patch: &str) -> String {
    let new = &file.filename;
    let old = file.previous_filename.as_deref().unwrap_or(new);
    let mut text = format!("diff --git a/{old} b/{new}\n");
    text.push_str(&match file.status.as_str() {
        "added" => format!("new file mode 100644\n--- /dev/null\n+++ b/{new}\n"),
        "removed" => format!("deleted file mode 100644\n--- a/{old}\n+++ /dev/null\n"),
        "renamed" => {
            format!("rename from {old}\nrename to {new}\n--- a/{old}\n+++ b/{new}\n")
        }
        _ => format!("--- a/{old}\n+++ b/{new}\n"),
    });
    text.push_str(patch);
    if !text.ends_with('\n') {
        text.push('\n');
    }
    text
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// App-wide GitHub state: endpoints, avatars, resolved SSH host aliases, the
/// clone dialog's repository lists and the data tabs share.
pub struct GitHubServices {
    pub endpoints: Endpoints,
    avatar_directory: PathBuf,
    avatars: HashMap<String, PathBuf>,
    ssh_hosts: Shared<HashMap<String, Option<String>>>,
    /// Counts sign-ins, so views reload after the same account signs in again.
    sign_ins: u64,
    /// Counts signing keys added to GitHub, so signature verdicts reload.
    signing_key_additions: u64,
    repository_directory: PathBuf,
    /// By GitHub login.
    repository_lists: HashMap<String, Entity<RepositoryList>>,
    feeds: Option<Entity<GitHubFeeds>>,
}

impl GitHubServices {
    pub fn new(cache_directory: PathBuf) -> Self {
        let avatar_directory = cache_directory.join("avatars");
        let avatars = std::fs::read_dir(&avatar_directory)
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .filter_map(|entry| {
                        let path = entry.path();
                        let login = path.file_stem()?.to_str()?.to_string();
                        Some((login, path))
                    })
                    .collect()
            })
            .unwrap_or_default();
        Self {
            endpoints: Endpoints::default(),
            avatar_directory,
            avatars,
            ssh_hosts: Arc::default(),
            sign_ins: 0,
            signing_key_additions: 0,
            repository_directory: cache_directory.join("repositories"),
            repository_lists: HashMap::new(),
            feeds: None,
        }
    }

    pub fn avatar(&self, login: &str) -> Option<&PathBuf> {
        self.avatars.get(login)
    }

    pub fn sign_ins(&self) -> u64 {
        self.sign_ins
    }
}

/// Records that a signing key was added to GitHub: its verdicts on commits
/// signed with that key may change.
pub fn note_signing_key_added(cx: &mut App) {
    cx.global_mut::<AppServices>().github.signing_key_additions += 1;
}

/// The app's shared GitHub data cache, created at startup.
pub fn feeds(cx: &mut App) -> Entity<GitHubFeeds> {
    if let Some(feeds) = &AppServices::global(cx).github.feeds {
        return feeds.clone();
    }
    let feeds = cx.new(|_| GitHubFeeds::default());
    cx.global_mut::<AppServices>().github.feeds = Some(feeds.clone());
    feeds
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FeedKind {
    /// Workflow runs, which change while they run.
    Runs,
    /// Pull requests, issues and the default branch.
    Lists,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FeedKey {
    pub login: String,
    pub slug: RepoSlug,
    pub kind: FeedKind,
}

pub struct Lists {
    pub pulls: Vec<PullRequest>,
    pub issues: Vec<Issue>,
    pub default_branch: String,
}

#[derive(Clone)]
pub enum FeedData {
    Runs(Arc<Vec<WorkflowRun>>),
    Lists(Arc<Lists>),
}

#[derive(Clone)]
pub struct FeedError {
    pub unauthorized: bool,
    pub message: SharedString,
}

#[derive(Clone)]
pub struct FeedResult {
    /// When the request started, so data counts as no newer than that.
    pub started: Instant,
    /// Counts the feed's results, so each tab applies each one once.
    pub version: u64,
    pub outcome: Result<FeedData, FeedError>,
}

#[derive(Default)]
struct Feed {
    latest: Option<FeedResult>,
    /// When the request in flight started.
    in_flight: Option<Instant>,
    /// Someone asked for data newer than the request in flight: ask again
    /// with these credentials once it ends.
    again: Option<Credentials>,
    task: Option<Task<()>>,
}

/// GitHub data shared by the tabs that show the same GitHub repository as
/// the same account, such as clones or worktrees of it: they ask GitHub
/// once, and a request in flight answers everyone who asks meanwhile.
#[derive(Default)]
pub struct GitHubFeeds {
    feeds: HashMap<FeedKey, Feed>,
}

impl GitHubFeeds {
    pub fn result(&self, key: &FeedKey) -> Option<&FeedResult> {
        self.feeds.get(key)?.latest.as_ref()
    }

    pub fn in_flight(&self, key: &FeedKey) -> bool {
        self.feeds
            .get(key)
            .is_some_and(|feed| feed.in_flight.is_some())
    }

    /// Fetches `key` unless a successful result started at most `max_age`
    /// ago exists, or a request in flight started that recently.
    pub fn request(
        &mut self,
        key: FeedKey,
        credentials: Credentials,
        max_age: Duration,
        cx: &mut Context<Self>,
    ) {
        let now = cx.background_executor().now();
        let recent = |started: Instant| now.duration_since(started) <= max_age;
        let feed = self.feeds.entry(key.clone()).or_default();
        if let Some(started) = feed.in_flight {
            if !recent(started) {
                feed.again = Some(credentials);
            }
            return;
        }
        if feed
            .latest
            .as_ref()
            .is_some_and(|result| result.outcome.is_ok() && recent(result.started))
        {
            return;
        }
        self.start(key, credentials, cx);
    }

    fn start(&mut self, key: FeedKey, credentials: Credentials, cx: &mut Context<Self>) {
        let started = cx.background_executor().now();
        let feed = self.feeds.entry(key.clone()).or_default();
        // The default branch rarely changes; ask for it only once.
        let default_branch = match &feed.latest {
            Some(FeedResult {
                outcome: Ok(FeedData::Lists(lists)),
                ..
            }) => Some(lists.default_branch.clone()),
            _ => None,
        };
        let kind = key.kind;
        let slug = key.slug.clone();
        let fetch = cx
            .background_spawn(async move { fetch_feed(kind, &credentials, &slug, default_branch) });
        feed.in_flight = Some(started);
        feed.task = Some(cx.spawn(async move |this, cx| {
            let outcome = fetch.await.map_err(|error| FeedError {
                unauthorized: matches!(error, GitHubError::Unauthorized),
                message: error.to_string().into(),
            });
            this.update(cx, |this, cx| this.finish(key, started, outcome, cx))
                .log_err();
        }));
        cx.notify();
    }

    fn finish(
        &mut self,
        key: FeedKey,
        started: Instant,
        outcome: Result<FeedData, FeedError>,
        cx: &mut Context<Self>,
    ) {
        let Some(feed) = self.feeds.get_mut(&key) else {
            return;
        };
        let version = feed.latest.as_ref().map_or(0, |result| result.version) + 1;
        feed.latest = Some(FeedResult {
            started,
            version,
            outcome,
        });
        feed.in_flight = None;
        if let Some(credentials) = feed.again.take() {
            self.start(key, credentials, cx);
        }
        cx.notify();
    }
}

fn fetch_feed(
    kind: FeedKind,
    credentials: &Credentials,
    slug: &RepoSlug,
    default_branch: Option<String>,
) -> Result<FeedData, GitHubError> {
    let client = credentials.client()?;
    match kind {
        FeedKind::Runs => Ok(FeedData::Runs(Arc::new(client.workflow_runs(slug)?))),
        FeedKind::Lists => {
            let pulls = client.pull_requests(slug)?;
            // Repositories can turn issues off; that isn't an error worth showing.
            let issues = client.issues(slug).log_err().unwrap_or_default();
            let default_branch = match default_branch {
                Some(branch) => branch,
                None => client.repository(slug)?.default_branch,
            };
            Ok(FeedData::Lists(Arc::new(Lists {
                pulls,
                issues,
                default_branch,
            })))
        }
    }
}

fn keychain_error(error: ConfigError) -> GitHubError {
    GitHubError::Api {
        status: 0,
        message: format!("Couldn't read the GitHub token from the keychain: {error}"),
    }
}

/// Renew an expiring token this long before GitHub stops accepting it.
const RENEW_MARGIN_SECONDS: i64 = 10 * 60;

/// One renewal at a time: GitHub rotates the refresh token, so a second
/// renewal running at the same time would send one that no longer works.
static RENEWING: Mutex<()> = Mutex::new(());

/// What renews an expiring token, kept as JSON in the keychain next to it.
#[derive(Debug, Deserialize)]
struct TokenRenewal {
    refresh_token: String,
    /// Unix seconds when the access token expires.
    expires_at: i64,
}

impl TokenRenewal {
    fn due(&self) -> bool {
        self.expires_at - chrono::Utc::now().timestamp() < RENEW_MARGIN_SECONDS
    }
}

fn token_key(profile_id: &str, login: &str) -> SecretKey {
    SecretKey {
        profile_id: profile_id.to_string(),
        host: HOST.to_string(),
        username: login.to_string(),
    }
}

/// Where the refresh token of a github.com token is kept: under a host no
/// HTTPS account uses, so it never answers a git prompt.
fn renewal_key(profile_id: &str, login: &str) -> SecretKey {
    SecretKey {
        profile_id: profile_id.to_string(),
        host: format!("{HOST}#refresh"),
        username: login.to_string(),
    }
}

/// Saves the HTTPS token of `key`. For github.com it also drops a refresh
/// token, which would otherwise replace this token at the next renewal.
pub fn store_https_token(
    secrets: &dyn SecretStore,
    key: &SecretKey,
    token: &str,
) -> Result<(), ConfigError> {
    secrets.set(key, token)?;
    if key.host == HOST {
        secrets.delete(&renewal_key(&key.profile_id, &key.username))?;
    }
    Ok(())
}

/// Removes the HTTPS token of `key` and, for github.com, its refresh token.
pub fn delete_https_token(secrets: &dyn SecretStore, key: &SecretKey) -> Result<(), ConfigError> {
    secrets.delete(key)?;
    if key.host == HOST {
        secrets.delete(&renewal_key(&key.profile_id, &key.username))?;
    }
    Ok(())
}

fn store_grant(
    secrets: &dyn SecretStore,
    profile_id: &str,
    login: &str,
    grant: &TokenGrant,
) -> Result<(), ConfigError> {
    secrets.set(&token_key(profile_id, login), &grant.access_token)?;
    let renewal_key = renewal_key(profile_id, login);
    match (&grant.refresh_token, grant.expires_in) {
        (Some(refresh_token), Some(expires_in)) => {
            let expires_at =
                chrono::Utc::now().timestamp() + i64::try_from(expires_in).unwrap_or(i64::MAX / 2);
            let renewal = serde_json::json!({
                "refresh_token": refresh_token,
                "expires_at": expires_at,
            });
            secrets.set(&renewal_key, &renewal.to_string())
        }
        _ => secrets.delete(&renewal_key),
    }
}

/// The PATH to look `gh` up in: the login-shell PATH git was found with, since
/// apps started from Finder inherit a minimal PATH.
fn tool_path_env(cx: &App) -> Option<OsString> {
    AppServices::global(cx)
        .git
        .as_ref()
        .and_then(|git| git.path_env().map(|path| path.to_os_string()))
        .or_else(|| std::env::var_os("PATH"))
}

/// The GitHub CLI's token for `login`, or for its active account. `gh`
/// refreshes expiring tokens itself and replaces them on every sign-in, so
/// this is read fresh each time rather than copied.
fn github_cli_token(path_env: Option<OsString>, login: Option<&str>) -> Result<String, String> {
    let current = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    let gh = which::which_in("gh", path_env, current)
        .map_err(|_| "The GitHub CLI (gh) isn't installed.".to_string())?;
    let mut command = std::process::Command::new(gh);
    command.args(["auth", "token", "--hostname", HOST]);
    if let Some(login) = login {
        command.args(["--user", login]);
    }
    // Without a hidden console, gh flashes a console window on Windows.
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        std::os::windows::process::CommandExt::creation_flags(&mut command, CREATE_NO_WINDOW);
    }
    let output = command
        .output()
        .map_err(|error| format!("Couldn't run gh: {error}"))?;
    let token = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if !output.status.success() || token.is_empty() {
        return Err(match login {
            Some(login) => {
                format!("The GitHub CLI isn't signed in as {login}. Run `gh auth login`.")
            }
            None => "The GitHub CLI isn't signed in. Run `gh auth login` first.".to_string(),
        });
    }
    Ok(token)
}

/// Hands out a profile's GitHub token to git and the API: from the GitHub CLI
/// when the account came from there, else from the keychain, renewed shortly
/// before an expiring token runs out. Its methods block; call them off the UI
/// thread.
#[derive(Clone)]
pub struct GitHubTokens {
    secrets: Arc<dyn SecretStore>,
    endpoints: Endpoints,
    /// The PATH `gh` is looked up in.
    path_env: Option<OsString>,
}

impl GitHubTokens {
    pub fn new(
        secrets: Arc<dyn SecretStore>,
        endpoints: Endpoints,
        path_env: Option<OsString>,
    ) -> Self {
        Self {
            secrets,
            endpoints,
            path_env,
        }
    }

    pub fn for_app(cx: &App) -> Self {
        let services = AppServices::global(cx);
        Self::new(
            services.secrets.clone(),
            services.github.endpoints.clone(),
            tool_path_env(cx),
        )
    }

    pub fn secrets(&self) -> &dyn SecretStore {
        &*self.secrets
    }

    pub fn endpoints(&self) -> &Endpoints {
        &self.endpoints
    }

    /// The token of `account`; `None` when the keychain has none.
    pub fn token(
        &self,
        profile_id: &str,
        account: &GitHubAccount,
    ) -> Result<Option<String>, GitHubError> {
        match account.token_source {
            TokenSource::GithubCli => github_cli_token(self.path_env.clone(), Some(&account.login))
                .map(Some)
                .map_err(|message| GitHubError::Api { status: 0, message }),
            TokenSource::Keychain => self.keychain_token(profile_id, &account.login),
        }
    }

    fn keychain_token(&self, profile_id: &str, login: &str) -> Result<Option<String>, GitHubError> {
        let key = token_key(profile_id, login);
        let renewal = self.renewal(profile_id, login)?;
        if !renewal.as_ref().is_some_and(TokenRenewal::due) {
            return self.secrets.get(&key).map_err(keychain_error);
        }
        let _renewing = lock(&RENEWING);
        // Another task may have renewed the token while this one waited.
        let Some(renewal) = self.renewal(profile_id, login)?.filter(TokenRenewal::due) else {
            return self.secrets.get(&key).map_err(keychain_error);
        };
        match refresh_access_token(&self.endpoints, CLIENT_ID, &renewal.refresh_token) {
            Ok(grant) => {
                store_grant(&*self.secrets, profile_id, login, &grant).map_err(keychain_error)?;
                Ok(Some(grant.access_token))
            }
            Err(error) => {
                tracing::warn!("couldn't renew the GitHub token of {login}: {error}");
                // GitHub never accepts a rejected refresh token again; only a new
                // sign-in helps, so stop sending it on every call.
                if matches!(error, GitHubError::Unauthorized) {
                    self.secrets
                        .delete(&renewal_key(profile_id, login))
                        .log_err();
                }
                self.secrets.get(&key).map_err(keychain_error)
            }
        }
    }

    fn renewal(&self, profile_id: &str, login: &str) -> Result<Option<TokenRenewal>, GitHubError> {
        let Some(json) = self
            .secrets
            .get(&renewal_key(profile_id, login))
            .map_err(keychain_error)?
        else {
            return Ok(None);
        };
        Ok(serde_json::from_str(&json).log_err())
    }
}

/// What a background task needs to call GitHub as a profile.
#[derive(Clone)]
pub struct Credentials {
    profile_id: String,
    account: GitHubAccount,
    tokens: GitHubTokens,
}

impl Credentials {
    pub fn for_profile(profile: &Profile, cx: &App) -> Option<Credentials> {
        Some(Credentials {
            profile_id: profile.id.clone(),
            account: profile.github.clone()?,
            tokens: GitHubTokens::for_app(cx),
        })
    }

    pub fn active(cx: &App) -> Option<Credentials> {
        Self::for_profile(AppServices::global(cx).active_profile(), cx)
    }

    pub fn profile_id(&self) -> &str {
        &self.profile_id
    }

    pub fn login(&self) -> &str {
        &self.account.login
    }

    /// Reads the keychain or runs `gh`, and may renew the token; run it off
    /// the UI thread.
    pub fn client(&self) -> Result<GitHubClient, GitHubError> {
        let token = self
            .tokens
            .token(&self.profile_id, &self.account)?
            .ok_or(GitHubError::Unauthorized)?;
        Ok(GitHubClient::new(self.tokens.endpoints.clone(), token))
    }
}

/// The profile's GitHub sign-in as seen by git on an HTTPS github.com remote.
/// Ryft never asks for a password there, so git failing to authenticate means
/// GitHub rejected the sign-in, or the profile has none.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GitHubSignIn {
    /// The login whose token git sends.
    SignedIn(String),
    SignedOut,
}

/// The sign-in git uses for `remote_url`, or `None` when it isn't an HTTPS
/// remote on github.com.
pub fn github_sign_in(profile: &Profile, remote_url: &str) -> Option<GitHubSignIn> {
    let authority = remote_url.strip_prefix("https://")?.split('/').next()?;
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    host.eq_ignore_ascii_case(HOST)
        .then(|| match &profile.github {
            Some(account) => GitHubSignIn::SignedIn(account.login.clone()),
            None => GitHubSignIn::SignedOut,
        })
}

fn download_avatar(directory: &Path, login: &str, url: &str) -> Result<PathBuf, GitHubError> {
    let separator = if url.contains('?') { '&' } else { '?' };
    let bytes = ryft_github::download(&format!("{url}{separator}s=96"))?;
    let write = || -> std::io::Result<PathBuf> {
        std::fs::create_dir_all(directory)?;
        let path = directory.join(format!("{login}.png"));
        let partial = directory.join(format!("{login}.png.partial"));
        std::fs::write(&partial, bytes)?;
        std::fs::rename(&partial, &path)?;
        Ok(path)
    };
    write().map_err(|error| GitHubError::Api {
        status: 0,
        message: format!("Couldn't save the avatar: {error}"),
    })
}

/// Creates the shared GitHub data cache, and downloads avatars of signed-in
/// profiles that aren't cached yet, such as after moving the configuration
/// to another machine.
pub fn init(cx: &mut App) {
    feeds(cx);
    let services = AppServices::global(cx);
    let missing: Vec<GitHubAccount> = services
        .profiles
        .profiles
        .iter()
        .filter_map(|profile| profile.github.clone())
        .filter(|account| services.github.avatar(&account.login).is_none())
        .collect();
    let directory = services.github.avatar_directory.clone();
    for account in missing {
        let directory = directory.clone();
        let task = cx.background_spawn(async move {
            download_avatar(&directory, &account.login, &account.avatar_url)
                .map(|path| (account.login, path))
        });
        cx.spawn(async move |cx| {
            if let Some((login, path)) = task.await.log_err() {
                cx.update(|cx| {
                    cx.global_mut::<AppServices>()
                        .github
                        .avatars
                        .insert(login, path);
                    cx.refresh_windows();
                });
            }
        })
        .detach();
    }
}

/// The profile's GitHub avatar, or its color dot without one.
pub fn profile_avatar(profile: &Profile, size: Pixels, cx: &App) -> AnyElement {
    let avatar = profile
        .github
        .as_ref()
        .and_then(|account| AppServices::global(cx).github.avatar(&account.login));
    match avatar {
        Some(path) => img(path.clone())
            .flex_none()
            .size(size)
            .rounded_full()
            .into_any_element(),
        None => div()
            .flex_none()
            .size(size)
            .rounded_full()
            .bg(lane_color(profile.color))
            .into_any_element(),
    }
}

/// How a sign-in got its token.
pub enum SignInToken {
    /// From GitHub's device flow; it may expire and come with a refresh token.
    Device(TokenGrant),
    /// A token the user pasted.
    Pasted(String),
    /// The GitHub CLI's token. The account keeps reading it from `gh`.
    GithubCli(String),
}

impl SignInToken {
    fn access_token(&self) -> &str {
        match self {
            SignInToken::Device(grant) => &grant.access_token,
            SignInToken::Pasted(token) | SignInToken::GithubCli(token) => token,
        }
    }

    fn source(&self) -> TokenSource {
        match self {
            SignInToken::GithubCli(_) => TokenSource::GithubCli,
            SignInToken::Device(_) | SignInToken::Pasted(_) => TokenSource::Keychain,
        }
    }
}

/// Verifies the token, stores it and attaches the account to the profile,
/// which also makes HTTPS fetches and pushes to github.com use it.
pub fn finish_sign_in(
    profile_id: String,
    token: SignInToken,
    cx: &mut App,
) -> Task<Result<String, SharedString>> {
    let services = AppServices::global(cx);
    let endpoints = services.github.endpoints.clone();
    let secrets = services.secrets.clone();
    let directory = services.github.avatar_directory.clone();
    let key_profile = profile_id.clone();
    let token_source = token.source();
    let method = match &token {
        SignInToken::Device(_) => SignInMethod::DeviceFlow,
        SignInToken::Pasted(_) => SignInMethod::Token,
        SignInToken::GithubCli(_) => SignInMethod::GhCli,
    };
    let task = cx.background_spawn(async move {
        let client = GitHubClient::new(endpoints, token.access_token().to_string());
        let user = client.current_user()?;
        let email = client.primary_email().log_err().flatten();
        let avatar = download_avatar(&directory, &user.login, &user.avatar_url).log_err();
        let key = token_key(&key_profile, &user.login);
        match &token {
            SignInToken::Device(grant) => store_grant(&*secrets, &key_profile, &user.login, grant),
            SignInToken::Pasted(token) => store_https_token(&*secrets, &key, token),
            // A stored copy would only go stale: `gh` replaces its tokens.
            SignInToken::GithubCli(_) => delete_https_token(&*secrets, &key),
        }
        .map_err(keychain_error)?;
        Ok::<_, GitHubError>((user, email, avatar))
    });
    cx.spawn(async move |cx| {
        let finished = task.await;
        let outcome = if finished.is_ok() {
            TelemetryOutcome::Succeeded
        } else {
            TelemetryOutcome::Failed
        };
        cx.update(|cx| record_sign_in(method, outcome, cx));
        let (user, email, avatar) =
            finished.map_err(|error| SharedString::from(error.to_string()))?;
        let login = user.login.clone();
        cx.update(|cx| {
            let services = cx.global_mut::<AppServices>();
            if let Some(path) = avatar {
                services.github.avatars.insert(login.clone(), path);
            }
            // The same account signing in again still needs a fresh start.
            services.github.sign_ins += 1;
            AppServices::update_profiles(cx, |profiles, _| {
                let Some(profile) = profiles.find_mut(&profile_id) else {
                    return;
                };
                if let Some(previous) = profile.github.take()
                    && previous.login != user.login
                {
                    profile.https_accounts.retain(|account| {
                        !(account.host == HOST && account.username == previous.login)
                    });
                }
                if !profile
                    .https_accounts
                    .iter()
                    .any(|account| account.host == HOST && account.username == user.login)
                {
                    profile.https_accounts.push(HttpsAccount {
                        host: HOST.to_string(),
                        username: user.login.clone(),
                    });
                }
                if profile.author_name.trim().is_empty() {
                    profile.author_name = user.name.clone().unwrap_or_else(|| user.login.clone());
                }
                if profile.author_email.trim().is_empty() {
                    profile.author_email = email.unwrap_or_else(|| {
                        format!("{}+{}@users.noreply.github.com", user.id, user.login)
                    });
                }
                profile.github = Some(GitHubAccount {
                    login: user.login.clone(),
                    user_id: user.id,
                    name: user.name.clone(),
                    avatar_url: user.avatar_url.clone(),
                    token_source,
                });
            });
        });
        Ok(login)
    })
}

/// Removes the GitHub account and its token from the profile.
pub fn sign_out(profile_id: &str, cx: &mut App) {
    let services = AppServices::global(cx);
    let Some(account) = services
        .profiles
        .find(profile_id)
        .and_then(|profile| profile.github.clone())
    else {
        return;
    };
    let secrets = services.secrets.clone();
    let key = token_key(profile_id, &account.login);
    cx.background_spawn(async move {
        delete_https_token(&*secrets, &key).log_err();
    })
    .detach();
    crate::telemetry::record(cx, Event::GithubSignedOut {});
    AppServices::update_profiles(cx, |profiles, _| {
        if let Some(profile) = profiles.find_mut(profile_id) {
            profile.github = None;
            profile
                .https_accounts
                .retain(|https| !(https.host == HOST && https.username == account.login));
        }
    });
}

fn report_sign_in(result: Result<String, SharedString>, window: &mut Window, cx: &mut App) {
    match result {
        Ok(login) => window.push_notification(
            Notification::success(format!("Signed in to GitHub as {login}")),
            cx,
        ),
        Err(error) => window.push_notification(
            Notification::error(error)
                .title("GitHub sign-in failed")
                .autohide(false),
            cx,
        ),
    }
}

/// Signs in with the account the GitHub CLI (`gh`) is logged in to.
pub fn sign_in_with_github_cli(profile_id: String, window: &mut Window, cx: &mut App) {
    let path_env = tool_path_env(cx);
    let token = cx.background_spawn(async move { github_cli_token(path_env, None) });
    let window_handle = window.window_handle();
    cx.spawn(async move |cx| {
        let result = match token.await {
            Ok(token) => match cx
                .update(|cx| finish_sign_in(profile_id, SignInToken::GithubCli(token), cx))
                .await
            {
                Ok(login) => Ok(login),
                Err(error) => Err(error),
            },
            Err(error) => {
                cx.update(|cx| record_sign_in(SignInMethod::GhCli, TelemetryOutcome::Failed, cx));
                Err(SharedString::from(error))
            }
        };
        window_handle
            .update(cx, |_, window, cx| report_sign_in(result, window, cx))
            .log_err();
    })
    .detach();
}

enum DeviceState {
    Requesting,
    Waiting(DeviceCode),
    Finishing,
    Failed(SharedString),
}

/// GitHub's device flow: show a code, open github.com/login/device, poll.
pub struct DeviceSignIn {
    profile_id: String,
    state: DeviceState,
    task: Task<()>,
}

impl DeviceSignIn {
    fn new(profile_id: String, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut sign_in = Self {
            profile_id,
            state: DeviceState::Requesting,
            task: Task::ready(()),
        };
        sign_in.start(window, cx);
        sign_in
    }

    fn fail(&mut self, message: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.state = DeviceState::Failed(message.into());
        cx.notify();
    }

    fn start(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.state = DeviceState::Requesting;
        cx.notify();
        let endpoints = AppServices::global(cx).github.endpoints.clone();
        let request_endpoints = endpoints.clone();
        let request = cx.background_spawn(async move {
            request_device_code(&request_endpoints, CLIENT_ID, SIGN_IN_SCOPES)
        });
        self.task = cx.spawn_in(window, async move |this, cx| {
            let code = match request.await {
                Ok(code) => code,
                Err(error) => {
                    cx.update(|_, cx| {
                        record_sign_in(SignInMethod::DeviceFlow, TelemetryOutcome::Failed, cx)
                    })
                    .log_err();
                    this.update(cx, |this, cx| this.fail(error.to_string(), cx))
                        .log_err();
                    return;
                }
            };
            let mut interval = code.interval.max(1);
            if this
                .update(cx, |this, cx| {
                    this.state = DeviceState::Waiting(code.clone());
                    cx.notify();
                })
                .is_err()
            {
                return;
            }
            let token = loop {
                cx.background_executor()
                    .timer(Duration::from_secs(interval))
                    .await;
                let poll_endpoints = endpoints.clone();
                let device_code = code.device_code.clone();
                let poll = cx
                    .background_spawn(async move {
                        poll_device_code(&poll_endpoints, CLIENT_ID, &device_code)
                    })
                    .await;
                let denied = matches!(poll, Ok(DevicePoll::Denied));
                let failure = match poll {
                    Ok(DevicePoll::Pending) => continue,
                    Ok(DevicePoll::SlowDown(seconds)) => {
                        interval = seconds;
                        continue;
                    }
                    Ok(DevicePoll::Authorized(token)) => break token,
                    Ok(DevicePoll::Expired) => "The code expired. Try again.".to_string(),
                    Ok(DevicePoll::Denied) => "Ryft wasn't authorized on GitHub.".to_string(),
                    Err(error) => error.to_string(),
                };
                let outcome = if denied {
                    TelemetryOutcome::Cancelled
                } else {
                    TelemetryOutcome::Failed
                };
                cx.update(|_, cx| record_sign_in(SignInMethod::DeviceFlow, outcome, cx))
                    .log_err();
                this.update(cx, |this, cx| this.fail(failure, cx)).log_err();
                return;
            };
            let Ok(profile_id) = this.update(cx, |this, cx| {
                this.state = DeviceState::Finishing;
                cx.notify();
                this.profile_id.clone()
            }) else {
                return;
            };
            let Ok(finish) =
                cx.update(|_, cx| finish_sign_in(profile_id, SignInToken::Device(token), cx))
            else {
                return;
            };
            match finish.await {
                Ok(login) => {
                    cx.update(|window, cx| {
                        window.close_dialog(cx);
                        report_sign_in(Ok(login), window, cx);
                    })
                    .log_err();
                }
                Err(error) => {
                    this.update(cx, |this, cx| this.fail(error, cx)).log_err();
                }
            }
        });
    }
}

fn record_sign_in(method: SignInMethod, outcome: TelemetryOutcome, cx: &mut App) {
    crate::telemetry::record(cx, Event::GithubSignIn { method, outcome });
}

impl Render for DeviceSignIn {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let waiting_row = |label: &'static str| {
            h_flex()
                .gap_2()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child(Spinner::new().xsmall())
                .child(label)
        };
        let content = match &self.state {
            DeviceState::Requesting => waiting_row("Contacting GitHub…").into_any_element(),
            DeviceState::Finishing => waiting_row("Signing in…").into_any_element(),
            DeviceState::Failed(message) => v_flex()
                .gap_3()
                .child(
                    div()
                        .text_sm()
                        .text_color(cx.theme().danger)
                        .child(message.clone()),
                )
                .child(
                    h_flex().child(
                        Button::new("github-device-retry")
                            .outline()
                            .small()
                            .label("Try Again")
                            .on_click(cx.listener(|this, _, window, cx| this.start(window, cx))),
                    ),
                )
                .into_any_element(),
            DeviceState::Waiting(code) => {
                let user_code = code.user_code.clone();
                let verification_uri = code.verification_uri.clone();
                v_flex()
                    .gap_3()
                    .child(
                        div()
                            .text_sm()
                            .child("Enter this code on GitHub to connect Ryft to your account:"),
                    )
                    .child(
                        h_flex().justify_center().child(
                            div()
                                .id("github-user-code")
                                .px_5()
                                .py_2()
                                .rounded(cx.theme().radius)
                                .bg(cx.theme().secondary)
                                .font_family(cx.theme().mono_font_family.clone())
                                .text_2xl()
                                .child(user_code.clone()),
                        ),
                    )
                    .child(
                        Button::new("github-open-device")
                            .primary()
                            .w_full()
                            .label("Copy Code & Open GitHub")
                            .on_click(move |_, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(user_code.clone()));
                                cx.open_url(&verification_uri);
                            }),
                    )
                    .child(waiting_row("Waiting for you to authorize Ryft on GitHub…"))
                    .into_any_element()
            }
        };
        v_flex().gap_3().child(content)
    }
}

pub fn sign_in_active_profile(window: &mut Window, cx: &mut App) {
    let profile_id = AppServices::global(cx).active_profile().id.clone();
    open_device_sign_in(profile_id, window, cx);
}

pub fn open_device_sign_in(profile_id: String, window: &mut Window, cx: &mut App) {
    let view = cx.new(|cx| DeviceSignIn::new(profile_id, window, cx));
    window.open_dialog(cx, move |dialog, _, _| {
        dialog
            .title("Sign in to GitHub")
            .w(px(440.))
            .child(view.clone())
            .footer(
                DialogFooter::new().child(
                    DialogClose::new().child(
                        Button::new("github-device-cancel")
                            .outline()
                            .label("Cancel"),
                    ),
                ),
            )
    });
}

/// Signs in with a personal access token pasted by the user.
pub fn open_token_sign_in(profile_id: String, window: &mut Window, cx: &mut App) {
    let token = cx.new(|cx| {
        InputState::new(window, cx)
            .masked(true)
            .placeholder("ghp_… or github_pat_…")
    });
    let error: Entity<Option<SharedString>> = cx.new(|_| None);
    let verifying = cx.new(|_| false);
    window.open_dialog(cx, move |dialog, _, cx| {
        let ok_token = token.clone();
        let ok_error = error.clone();
        let ok_verifying = verifying.clone();
        let profile_id = profile_id.clone();
        let message = error.read(cx).clone();
        let busy = *verifying.read(cx);
        dialog
            .title("Sign in with a token")
            .w(px(460.))
            .child(
                v_flex()
                    .gap_3()
                    .child(
                        div()
                            .text_sm()
                            .text_color(cx.theme().muted_foreground)
                            .child("Create a token with the repo, workflow, read:org, user:email, write:ssh_signing_key and write:gpg_key scopes, then paste it here."),
                    )
                    .child(
                        h_flex().child(
                            Button::new("github-create-token")
                                .ghost()
                                .small()
                                .label("Create a token on GitHub")
                                .on_click(|_, _, cx| cx.open_url(TOKEN_SCOPES_URL)),
                        ),
                    )
                    .child(Input::new(&token).id("github-token"))
                    .when(busy, |this| {
                        this.child(
                            h_flex()
                                .gap_2()
                                .text_sm()
                                .child(Spinner::new().xsmall())
                                .child("Checking the token…"),
                        )
                    })
                    .when_some(message, |this, message| {
                        this.child(div().text_xs().text_color(cx.theme().danger).child(message))
                    }),
            )
            .footer(crate::dialogs::dialog_buttons("Sign In"))
            .on_ok(move |_, window, cx| {
                let value = ok_token.read(cx).value().trim().to_string();
                if value.is_empty() || *ok_verifying.read(cx) {
                    return false;
                }
                ok_verifying.update(cx, |busy, cx| {
                    *busy = true;
                    cx.notify();
                });
                let task = finish_sign_in(profile_id.clone(), SignInToken::Pasted(value), cx);
                let error = ok_error.clone();
                let verifying = ok_verifying.clone();
                let window_handle = window.window_handle();
                cx.spawn(async move |cx| {
                    let result = task.await;
                    window_handle
                        .update(cx, |_, window, cx| {
                            verifying.update(cx, |busy, cx| {
                                *busy = false;
                                cx.notify();
                            });
                            match result {
                                Ok(login) => {
                                    window.close_dialog(cx);
                                    report_sign_in(Ok(login), window, cx);
                                }
                                Err(message) => error.update(cx, |error, cx| {
                                    *error = Some(message);
                                    cx.notify();
                                }),
                            }
                        })
                        .log_err();
                })
                .detach();
                false
            })
    });
}

/// A small status icon for a run, job, step or commit.
pub fn check_icon(state: CheckState, cx: &App) -> Icon {
    use gpui_kit::assets::IconName;
    let (icon, color) = match state {
        CheckState::Success => (IconName::CircleCheck, cx.theme().success),
        CheckState::Failure => (IconName::CircleX, cx.theme().danger),
        CheckState::Pending => (IconName::CircleDot, cx.theme().warning),
        CheckState::Neutral => (IconName::CircleSlash, cx.theme().muted_foreground),
    };
    Icon::new(icon).text_color(color)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitHubRemote {
    pub name: String,
    pub slug: RepoSlug,
}

#[derive(Default)]
pub struct JobsState {
    pub jobs: Vec<Job>,
    pub loading: bool,
    pub error: Option<SharedString>,
}

pub struct LogState {
    pub run_id: u64,
    pub job_id: u64,
    pub title: SharedString,
    pub lines: Arc<Vec<SharedString>>,
    pub loading: bool,
    pub error: Option<SharedString>,
}

#[derive(Clone, Debug)]
pub enum GitHubEvent {
    Notice(SharedString),
    Failed {
        title: SharedString,
        message: SharedString,
    },
}

/// The GitHub side of an open repository: its remote on github.com, pull
/// requests, Actions runs and per-commit check states. Only the shown tab
/// polls; the data comes from the app's shared `GitHubFeeds`.
pub struct GitHubRepository {
    repository: Entity<Repository>,
    remote: Option<GitHubRemote>,
    remotes_key: Option<Vec<(String, String)>>,
    /// The active profile, its GitHub login and the sign-in count.
    account_key: Option<(String, String, u64)>,
    /// GitHub answered the last refresh with 401: the sign-in expired or was
    /// revoked.
    sign_in_rejected: bool,
    refs_fingerprint: u64,
    pulls: Vec<PullRequest>,
    issues: Vec<Issue>,
    pull_details: HashMap<u64, PullDetail>,
    pull_detail_task: Task<()>,
    /// Line comments written for the next review of each pull request.
    review_drafts: HashMap<u64, Vec<NewReviewComment>>,
    runs: Vec<WorkflowRun>,
    checks: Arc<HashMap<Oid, CommitChecks>>,
    /// GitHub's verdicts on commit signatures; `None` when GitHub doesn't
    /// have the commit.
    verifications: HashMap<Oid, Option<CommitVerification>>,
    pending_verification: Option<Oid>,
    selected_verification_task: Task<()>,
    /// The upstream head whose history's verdicts were last requested.
    branch_verification_head: Option<Oid>,
    branch_verification_task: Task<()>,
    signing_key_additions: u64,
    default_branch: Option<String>,
    /// A request for this tab's runs or lists is in flight.
    loading: bool,
    loaded: bool,
    runs_error: Option<SharedString>,
    lists_error: Option<SharedString>,
    jobs: HashMap<u64, JobsState>,
    log: Option<LogState>,
    version: u64,
    feeds: Entity<GitHubFeeds>,
    /// The versions of the shared runs and lists results last applied.
    applied_runs: u64,
    applied_lists: u64,
    /// When the requests behind the applied runs and lists started.
    runs_fetched: Option<Instant>,
    lists_fetched: Option<Instant>,
    /// The selection last seen, so opening a pull request or issue reloads
    /// stale lists once.
    last_selection: Option<Selection>,
    /// When the remote or account last changed: failures from before then
    /// aren't shown.
    cleared_at: Option<Instant>,
    shown: bool,
    detect_task: Task<()>,
    jobs_task: Task<()>,
    log_task: Task<()>,
    poll_task: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<GitHubEvent> for GitHubRepository {}

impl GitHubRepository {
    /// Creates the GitHub side of a hidden tab: `show` starts polling.
    pub fn new(repository: Entity<Repository>, cx: &mut Context<Self>) -> Self {
        let feeds = feeds(cx);
        let subscriptions = vec![
            cx.observe(&repository, |this, _, cx| this.sync(cx)),
            cx.observe_global::<AppServices>(|this, cx| this.sync(cx)),
            cx.observe(&feeds, |this, _, cx| this.apply_feeds(cx)),
        ];
        let mut github = Self {
            repository,
            remote: None,
            remotes_key: None,
            account_key: None,
            sign_in_rejected: false,
            refs_fingerprint: 0,
            pulls: Vec::new(),
            issues: Vec::new(),
            pull_details: HashMap::new(),
            pull_detail_task: Task::ready(()),
            review_drafts: HashMap::new(),
            runs: Vec::new(),
            checks: Arc::default(),
            verifications: HashMap::new(),
            pending_verification: None,
            selected_verification_task: Task::ready(()),
            branch_verification_head: None,
            branch_verification_task: Task::ready(()),
            signing_key_additions: 0,
            default_branch: None,
            loading: false,
            loaded: false,
            runs_error: None,
            lists_error: None,
            jobs: HashMap::new(),
            log: None,
            version: 0,
            feeds,
            applied_runs: 0,
            applied_lists: 0,
            runs_fetched: None,
            lists_fetched: None,
            last_selection: None,
            cleared_at: None,
            shown: false,
            detect_task: Task::ready(()),
            jobs_task: Task::ready(()),
            log_task: Task::ready(()),
            poll_task: Task::ready(()),
            _subscriptions: subscriptions,
        };
        github.sync(cx);
        github
    }

    /// Starts polling when the tab is shown, and catches up on what changed
    /// while it was hidden.
    pub fn show(&mut self, cx: &mut Context<Self>) {
        if self.shown {
            return;
        }
        self.shown = true;
        self.poll_task = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(POLL_TICK).await;
                if this.update(cx, |this, cx| this.poll(cx)).is_err() {
                    return;
                }
            }
        });
        let refs_changed = self.loaded
            && self
                .repository
                .read(cx)
                .snapshot()
                .is_some_and(|snapshot| snapshot.refs_fingerprint != self.refs_fingerprint);
        if refs_changed {
            self.refresh(cx);
        } else {
            self.refresh_feeds(Some(POLL_TICK), Some(RECENT), cx);
        }
    }

    /// Stops polling while the tab is hidden.
    pub fn hide(&mut self) {
        self.shown = false;
        self.poll_task = Task::ready(());
    }

    /// One poll tick: runs while one runs, else once a minute; pull
    /// requests and issues every few minutes.
    pub(crate) fn poll(&mut self, cx: &mut Context<Self>) {
        if !self.shown || self.sign_in_rejected {
            return;
        }
        let now = cx.background_executor().now();
        let due = |fetched: Option<Instant>, interval: Duration| {
            fetched.is_none_or(|fetched| now.duration_since(fetched) >= interval)
        };
        let busy = self
            .runs
            .iter()
            .any(|run| run.state() == CheckState::Pending);
        let runs = (busy || due(self.runs_fetched, RUNS_IDLE_INTERVAL)).then_some(POLL_REUSE);
        let lists = due(self.lists_fetched, LISTS_INTERVAL).then_some(POLL_REUSE);
        if runs.is_some() || lists.is_some() {
            self.refresh_feeds(runs, lists, cx);
        }
    }

    pub fn remote(&self) -> Option<&GitHubRemote> {
        self.remote.as_ref()
    }

    pub fn is_signed_in(&self) -> bool {
        self.account_key.is_some() && !self.sign_in_rejected
    }

    /// Signed in, but GitHub no longer accepts that sign-in.
    pub fn sign_in_rejected(&self) -> bool {
        self.sign_in_rejected
    }

    pub fn pulls(&self) -> &[PullRequest] {
        &self.pulls
    }

    pub fn pull(&self, number: u64) -> Option<&PullRequest> {
        self.pulls.iter().find(|pull| pull.number == number)
    }

    pub fn pull_detail(&self, number: u64) -> Option<&PullDetail> {
        self.pull_details.get(&number)
    }

    /// The diff of `path` in pull request `number`, from the files GitHub
    /// listed for it.
    pub fn pull_file_patch(&self, number: u64, path: &str) -> PullPatch {
        let Some(files) = self
            .pull_details
            .get(&number)
            .and_then(|detail| detail.files.as_ref())
        else {
            return PullPatch::Loading;
        };
        match files.files.iter().find(|file| file.filename == path) {
            Some(file) => match &file.patch {
                Some(patch) => PullPatch::Text(pull_file_patch_text(file, patch)),
                None => PullPatch::Missing,
            },
            None => PullPatch::Missing,
        }
    }

    pub fn review_drafts(&self, number: u64) -> &[NewReviewComment] {
        self.review_drafts
            .get(&number)
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    pub fn add_review_comment(
        &mut self,
        number: u64,
        comment: NewReviewComment,
        cx: &mut Context<Self>,
    ) {
        self.review_drafts.entry(number).or_default().push(comment);
        cx.notify();
    }

    pub fn remove_review_comment(&mut self, number: u64, index: usize, cx: &mut Context<Self>) {
        if let Some(drafts) = self.review_drafts.get_mut(&number)
            && index < drafts.len()
        {
            drafts.remove(index);
            cx.notify();
        }
    }

    /// Submits a review of the pull request's head commit with the drafted
    /// line comments, which are kept when GitHub refuses it.
    pub fn submit_review(
        &mut self,
        number: u64,
        event: ReviewEvent,
        body: String,
        cx: &mut Context<Self>,
    ) {
        let (Some(remote), Some(credentials)) = (self.remote.clone(), Credentials::active(cx))
        else {
            return;
        };
        let Some(commit_id) = self.pull(number).map(|pull| pull.head.sha.clone()) else {
            return;
        };
        let review = NewReview {
            commit_id,
            event,
            body,
            comments: self.review_drafts(number).to_vec(),
        };
        let task = cx.background_spawn(async move {
            credentials
                .client()?
                .submit_review(&remote.slug, number, &review)
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                match result {
                    Ok(()) => {
                        this.review_drafts.remove(&number);
                        this.pull_details.remove(&number);
                        this.load_pull_detail(number, cx);
                        cx.emit(GitHubEvent::Notice(
                            format!("Submitted review on #{number}").into(),
                        ));
                    }
                    Err(error) => cx.emit(GitHubEvent::Failed {
                        title: format!("Couldn't submit review on #{number}").into(),
                        message: error.to_string().into(),
                    }),
                }
                cx.notify();
            })
            .log_err();
        })
        .detach();
    }

    pub fn issues(&self) -> &[Issue] {
        &self.issues
    }

    pub fn issue(&self, number: u64) -> Option<&Issue> {
        self.issues.iter().find(|issue| issue.number == number)
    }

    /// Notifies when a run of the checked-out branch finishes while Ryft watches it.
    fn notify_finished_runs(&self, runs: &[WorkflowRun], cx: &mut Context<Self>) {
        let Some(branch) = self
            .repository
            .read(cx)
            .snapshot()
            .and_then(|snapshot| snapshot.head_branch().map(str::to_string))
        else {
            return;
        };
        for run in runs {
            let was_running = self
                .runs
                .iter()
                .any(|old| old.id == run.id && old.state() == CheckState::Pending);
            if !was_running || run.head_branch.as_deref() != Some(branch.as_str()) {
                continue;
            }
            match run.state() {
                CheckState::Failure => cx.emit(GitHubEvent::Failed {
                    title: format!("{} failed on {branch}", run_label(run)).into(),
                    message: run.display_title.clone().into(),
                }),
                CheckState::Success => cx.emit(GitHubEvent::Notice(
                    format!("{} passed on {branch}", run_label(run)).into(),
                )),
                _ => {}
            }
        }
    }

    pub fn load_pull_detail(&mut self, number: u64, cx: &mut Context<Self>) {
        let (Some(remote), Some(credentials)) = (self.remote.clone(), Credentials::active(cx))
        else {
            return;
        };
        let head_sha = self.pull(number).map(|pull| pull.head.sha.clone());
        let detail = self.pull_details.entry(number).or_default();
        detail.loading = true;
        let cached_head = detail.files.as_ref().map(|files| files.head_sha.clone());
        let fetch_files = head_sha.filter(|head| Some(head) != cached_head.as_ref());
        let task = cx.background_spawn(async move {
            let client = credentials.client()?;
            let status = client.pull_request_status(&remote.slug, number)?;
            let reviews = client.reviews(&remote.slug, number)?;
            // The merge state and reviews still show when the files fail.
            let files = fetch_files.map(|head| {
                client
                    .pull_request_files(&remote.slug, number)
                    .map(|files| PullFiles::new(head, files))
            });
            Ok::<_, GitHubError>((status, ryft_github::review_summary(&reviews), files))
        });
        self.pull_detail_task = cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                let detail = this.pull_details.entry(number).or_default();
                detail.loading = false;
                match result {
                    Ok((status, reviews, files)) => {
                        detail.status = Some(status);
                        detail.reviews = reviews;
                        match files {
                            Some(Ok(files)) => detail.files = Some(Arc::new(files)),
                            Some(Err(error)) => {
                                tracing::warn!("files of pull request #{number}: {error}")
                            }
                            None => {}
                        }
                    }
                    Err(error) => tracing::warn!("pull request #{number}: {error}"),
                }
                cx.notify();
            })
            .log_err();
        });
        cx.notify();
    }

    /// Merges or closes a pull request on GitHub, then refreshes.
    pub fn finish_pull(&mut self, number: u64, merge: Option<MergeMethod>, cx: &mut Context<Self>) {
        let (Some(remote), Some(credentials)) = (self.remote.clone(), Credentials::active(cx))
        else {
            return;
        };
        let task = cx.background_spawn(async move {
            let client = credentials.client()?;
            match merge {
                Some(method) => client.merge_pull_request(&remote.slug, number, method),
                None => client.close_pull_request(&remote.slug, number),
            }
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                match result {
                    Ok(()) => {
                        this.pulls.retain(|pull| pull.number != number);
                        this.pull_details.remove(&number);
                        this.review_drafts.remove(&number);
                        this.changed(cx);
                        let verb = if merge.is_some() { "Merged" } else { "Closed" };
                        cx.emit(GitHubEvent::Notice(
                            format!("{verb} pull request #{number}").into(),
                        ));
                    }
                    Err(error) => cx.emit(GitHubEvent::Failed {
                        title: format!("Couldn't update pull request #{number}").into(),
                        message: error.to_string().into(),
                    }),
                }
                this.refresh(cx);
            })
            .log_err();
        })
        .detach();
    }

    pub fn runs(&self) -> &[WorkflowRun] {
        &self.runs
    }

    pub fn run(&self, id: u64) -> Option<&WorkflowRun> {
        self.runs.iter().find(|run| run.id == id)
    }

    pub fn checks(&self, oid: Oid) -> Option<&CommitChecks> {
        self.checks.get(&oid)
    }

    /// GitHub's verdict on `oid`'s signature: `Some(None)` when GitHub
    /// doesn't have the commit, `None` before it was asked.
    pub fn verification(&self, oid: Oid) -> Option<&Option<CommitVerification>> {
        self.verifications.get(&oid)
    }

    pub fn jobs(&self, run_id: u64) -> Option<&JobsState> {
        self.jobs.get(&run_id)
    }

    pub fn log(&self) -> Option<&LogState> {
        self.log.as_ref()
    }

    pub fn default_branch(&self) -> Option<&str> {
        self.default_branch.as_deref()
    }

    pub fn loading(&self) -> bool {
        self.loading
    }

    pub fn error(&self) -> Option<&SharedString> {
        self.runs_error.as_ref().or(self.lists_error.as_ref())
    }

    /// Bumped whenever pull requests, runs or the connection state change.
    pub fn version(&self) -> u64 {
        self.version
    }

    fn changed(&mut self, cx: &mut Context<Self>) {
        self.version += 1;
        cx.notify();
    }

    fn sync(&mut self, cx: &mut Context<Self>) {
        let services = AppServices::global(cx);
        let sign_ins = services.github.sign_ins;
        let signing_key_additions = services.github.signing_key_additions;
        let account_key = Credentials::active(cx).map(|credentials| {
            (
                credentials.profile_id.clone(),
                credentials.login().to_string(),
                sign_ins,
            )
        });
        let repository = self.repository.read(cx);
        let snapshot = repository.snapshot().cloned();
        let selection = repository.selection();
        let open_file = repository.open_file().is_some();
        let Some(snapshot) = snapshot else {
            return;
        };
        let mut remotes: Vec<(String, String)> = snapshot
            .remotes
            .iter()
            .map(|remote| (remote.name.clone(), remote.url.clone()))
            .collect();
        // Prefer the HEAD branch's upstream remote, then origin.
        let preferred = snapshot
            .head_upstream()
            .map(|upstream| upstream.remote.clone());
        remotes.sort_by_key(|(name, _)| {
            (
                Some(name) != preferred.as_ref(),
                name != "origin",
                name.clone(),
            )
        });
        let account_changed = account_key != self.account_key;
        if account_changed {
            self.account_key = account_key;
            self.clear_feeds(cx);
            self.jobs.clear();
            self.log = None;
            self.sign_in_rejected = false;
            self.changed(cx);
        }
        if self.remotes_key.as_ref() != Some(&remotes) {
            self.remotes_key = Some(remotes.clone());
            self.detect_remote(remotes, cx);
        } else if account_changed {
            if self.shown {
                self.refresh(cx);
            } else {
                self.apply_feeds(cx);
            }
        } else if self.shown && snapshot.refs_fingerprint != self.refs_fingerprint && self.loaded {
            self.refresh(cx);
        }
        if signing_key_additions != self.signing_key_additions {
            self.signing_key_additions = signing_key_additions;
            self.verifications.clear();
            self.branch_verification_head = None;
            if self.shown {
                self.load_branch_verifications(cx);
            }
        }
        if self.shown {
            self.load_selected_verification(cx);
        }
        if selection != self.last_selection {
            self.last_selection = selection;
            if matches!(
                selection,
                Some(Selection::PullRequest(_) | Selection::Issue(_))
            ) {
                self.refresh_lists_if_stale(cx);
            }
        }
        if let Some(Selection::WorkflowRun(run_id)) = selection
            && !self.jobs.contains_key(&run_id)
        {
            self.load_jobs(run_id, cx);
        }
        if let Some(Selection::PullRequest(number)) = selection
            && !self.pull_details.contains_key(&number)
        {
            self.load_pull_detail(number, cx);
        }
        // A file diff or another selection replaces the log in the center.
        if let Some(log) = &self.log
            && (open_file || selection != Some(Selection::WorkflowRun(log.run_id)))
        {
            self.close_log(cx);
        }
    }

    fn detect_remote(&mut self, remotes: Vec<(String, String)>, cx: &mut Context<Self>) {
        let hosts = AppServices::global(cx).github.ssh_hosts.clone();
        let task = cx.background_spawn(async move {
            remotes.into_iter().find_map(|(name, url)| {
                let slug = ryft_github::github_slug(&url, |alias| {
                    lock(&hosts)
                        .entry(alias.to_string())
                        .or_insert_with(|| ryft_github::resolve_ssh_host(alias))
                        .clone()
                })?;
                Some(GitHubRemote { name, slug })
            })
        });
        self.detect_task = cx.spawn(async move |this, cx| {
            let remote = task.await;
            this.update(cx, |this, cx| {
                if this.remote != remote {
                    this.remote = remote;
                    this.clear_feeds(cx);
                    this.changed(cx);
                }
                if this.shown {
                    this.refresh_feeds(Some(POLL_TICK), Some(RECENT), cx);
                } else {
                    this.apply_feeds(cx);
                }
            })
            .log_err();
        });
    }

    /// Forgets the GitHub data of the previous remote or account.
    fn clear_feeds(&mut self, cx: &App) {
        self.default_branch = None;
        self.pulls.clear();
        self.issues.clear();
        self.runs.clear();
        self.checks = Arc::default();
        self.verifications.clear();
        self.branch_verification_head = None;
        self.loaded = false;
        self.runs_error = None;
        self.lists_error = None;
        self.applied_runs = 0;
        self.applied_lists = 0;
        self.runs_fetched = None;
        self.lists_fetched = None;
        self.cleared_at = Some(cx.background_executor().now());
    }

    /// Reloads runs, pull requests and issues from GitHub.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        // Commits GitHub didn't have may have been pushed since.
        self.verifications
            .retain(|_, verification| verification.is_some());
        self.refresh_feeds(Some(Duration::ZERO), Some(Duration::ZERO), cx);
    }

    /// Reloads pull requests and issues of the shown tab when they are
    /// older than a minute, as when opening one of them.
    pub fn refresh_lists_if_stale(&mut self, cx: &mut Context<Self>) {
        if self.shown {
            self.refresh_feeds(None, Some(RECENT), cx);
        }
    }

    /// Requests the runs and the lists unless the shared data is at most as
    /// old as the given ages; `None` leaves that feed alone.
    fn refresh_feeds(
        &mut self,
        runs: Option<Duration>,
        lists: Option<Duration>,
        cx: &mut Context<Self>,
    ) {
        if lists.is_some()
            && let Some(snapshot) = self.repository.read(cx).snapshot()
        {
            self.refs_fingerprint = snapshot.refs_fingerprint;
        }
        if let Some(max_age) = runs {
            self.request_feed(FeedKind::Runs, max_age, cx);
        }
        if let Some(max_age) = lists {
            self.request_feed(FeedKind::Lists, max_age, cx);
        }
        self.apply_feeds(cx);
        self.load_branch_verifications(cx);
        self.load_selected_verification(cx);
        cx.notify();
    }

    fn feed_key(&self, kind: FeedKind) -> Option<FeedKey> {
        Some(FeedKey {
            login: self.account_key.as_ref()?.1.clone(),
            slug: self.remote.as_ref()?.slug.clone(),
            kind,
        })
    }

    fn request_feed(&mut self, kind: FeedKind, max_age: Duration, cx: &mut Context<Self>) {
        let (Some(key), Some(credentials)) = (self.feed_key(kind), Credentials::active(cx)) else {
            return;
        };
        self.feeds
            .update(cx, |feeds, cx| feeds.request(key, credentials, max_age, cx));
    }

    /// Takes the shared results this tab hasn't applied yet.
    fn apply_feeds(&mut self, cx: &mut Context<Self>) {
        let feeds = self.feeds.read(cx);
        let keys = [
            self.feed_key(FeedKind::Runs),
            self.feed_key(FeedKind::Lists),
        ];
        let loading = keys.iter().flatten().any(|key| feeds.in_flight(key));
        let results: Vec<(FeedKind, FeedResult)> = keys
            .iter()
            .flatten()
            .filter_map(|key| {
                let applied = match key.kind {
                    FeedKind::Runs => self.applied_runs,
                    FeedKind::Lists => self.applied_lists,
                };
                let result = feeds.result(key)?;
                // A failure from before a new sign-in or remote says nothing
                // about them.
                let current = result.outcome.is_ok()
                    || self
                        .cleared_at
                        .is_none_or(|cleared| result.started >= cleared);
                (result.version > applied && current).then(|| (key.kind, result.clone()))
            })
            .collect();
        let loading_changed = loading != self.loading;
        self.loading = loading;
        if results.is_empty() {
            if loading_changed {
                cx.notify();
            }
            return;
        }
        for (kind, result) in results {
            self.apply_result(kind, result, cx);
        }
        self.changed(cx);
    }

    fn apply_result(&mut self, kind: FeedKind, result: FeedResult, cx: &mut Context<Self>) {
        match kind {
            FeedKind::Runs => {
                self.applied_runs = result.version;
                self.runs_fetched = Some(result.started);
            }
            FeedKind::Lists => {
                self.applied_lists = result.version;
                self.lists_fetched = Some(result.started);
            }
        }
        match result.outcome {
            Ok(data) => {
                self.loaded = true;
                self.sign_in_rejected = false;
                match data {
                    FeedData::Runs(runs) => {
                        self.checks = Arc::new(
                            ryft_github::commit_checks(&runs)
                                .into_iter()
                                .filter_map(|(sha, checks)| {
                                    Some((ryft_git::parse_oid(&sha).ok()?, checks))
                                })
                                .collect(),
                        );
                        self.notify_finished_runs(&runs, cx);
                        self.runs = runs.as_ref().clone();
                        self.runs_error = None;
                        // Hidden tabs ask GitHub nothing.
                        if self.shown {
                            self.refresh_selected_jobs(cx);
                        }
                    }
                    FeedData::Lists(lists) => {
                        self.pulls = lists.pulls.clone();
                        self.issues = lists.issues.clone();
                        self.default_branch = Some(lists.default_branch.clone());
                        self.lists_error = None;
                        if self.shown
                            && let Some(Selection::PullRequest(number)) =
                                self.repository.read(cx).selection()
                        {
                            self.load_pull_detail(number, cx);
                        }
                    }
                }
            }
            Err(error) => {
                self.sign_in_rejected = error.unauthorized;
                match kind {
                    FeedKind::Runs => self.runs_error = Some(error.message),
                    FeedKind::Lists => self.lists_error = Some(error.message),
                }
            }
        }
    }

    /// Asks GitHub for its verdict on the selected commit's signature, once.
    fn load_selected_verification(&mut self, cx: &mut Context<Self>) {
        let repository = self.repository.read(cx);
        let Some(Selection::Commit(oid)) = repository.selection() else {
            return;
        };
        let signed = repository
            .details()
            .details
            .as_ref()
            .is_some_and(|details| details.oid == oid && details.signature_format.is_some());
        if signed
            && !self.verifications.contains_key(&oid)
            && self.pending_verification != Some(oid)
        {
            self.load_verification(oid, cx);
        }
    }

    fn load_verification(&mut self, oid: Oid, cx: &mut Context<Self>) {
        let (Some(remote), Some(credentials)) = (self.remote.clone(), Credentials::active(cx))
        else {
            return;
        };
        self.pending_verification = Some(oid);
        let sha = oid.to_string();
        let task = cx.background_spawn(async move {
            credentials
                .client()?
                .commit_verification(&remote.slug, &sha)
        });
        self.selected_verification_task = cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                match result {
                    Ok(verification) => {
                        this.verifications.insert(oid, verification);
                    }
                    Err(GitHubError::Unauthorized) => this.sign_in_rejected = true,
                    Err(error) => tracing::warn!("signature verdict of {oid}: {error}"),
                }
                this.pending_verification = None;
                this.changed(cx);
            })
            .log_err();
        });
    }

    /// Asks GitHub for its verdicts on the newest commits of the checked-out
    /// branch's upstream, in one request, so graph rows can show them.
    fn load_branch_verifications(&mut self, cx: &mut Context<Self>) {
        let (Some(remote), Some(credentials)) = (self.remote.clone(), Credentials::active(cx))
        else {
            return;
        };
        let Some(head) = self
            .repository
            .read(cx)
            .snapshot()
            .and_then(|snapshot| snapshot.head_upstream())
            .filter(|upstream| upstream.remote == remote.name)
            .map(|upstream| upstream.oid)
        else {
            return;
        };
        if self.verifications.contains_key(&head) || self.branch_verification_head == Some(head) {
            return;
        }
        self.branch_verification_head = Some(head);
        let sha = head.to_string();
        let task = cx.background_spawn(async move {
            credentials
                .client()?
                .commit_verifications(&remote.slug, &sha)
        });
        self.branch_verification_task = cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| match result {
                Ok(verifications) => {
                    for (sha, verification) in verifications {
                        if let Ok(oid) = ryft_git::parse_oid(&sha) {
                            this.verifications.insert(oid, Some(verification));
                        }
                    }
                    // Not on GitHub: don't ask again until the upstream moves.
                    this.verifications.entry(head).or_insert(None);
                    this.changed(cx);
                }
                Err(error) => tracing::warn!("signature verdicts of {head}: {error}"),
            })
            .log_err();
        });
    }

    /// Keeps the jobs of the selected run current while it runs.
    fn refresh_selected_jobs(&mut self, cx: &mut Context<Self>) {
        if let Some(Selection::WorkflowRun(run_id)) = self.repository.read(cx).selection()
            && self.jobs.get(&run_id).is_none_or(|jobs| {
                jobs.jobs
                    .iter()
                    .any(|job| job.state() == CheckState::Pending)
                    || jobs.jobs.is_empty()
            })
        {
            self.load_jobs(run_id, cx);
        }
    }

    pub fn load_jobs(&mut self, run_id: u64, cx: &mut Context<Self>) {
        let (Some(remote), Some(credentials)) = (self.remote.clone(), Credentials::active(cx))
        else {
            return;
        };
        let entry = self.jobs.entry(run_id).or_default();
        entry.loading = true;
        let task =
            cx.background_spawn(async move { credentials.client()?.jobs(&remote.slug, run_id) });
        self.jobs_task = cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                let entry = this.jobs.entry(run_id).or_default();
                entry.loading = false;
                match result {
                    Ok(jobs) => {
                        entry.jobs = jobs;
                        entry.error = None;
                    }
                    Err(error) => entry.error = Some(error.to_string().into()),
                }
                cx.notify();
            })
            .log_err();
        });
        cx.notify();
    }

    pub fn open_log(&mut self, run_id: u64, job: &Job, cx: &mut Context<Self>) {
        let (Some(remote), Some(credentials)) = (self.remote.clone(), Credentials::active(cx))
        else {
            return;
        };
        let job_id = job.id;
        self.log = Some(LogState {
            run_id,
            job_id,
            title: job.name.clone().into(),
            lines: Arc::default(),
            loading: true,
            error: None,
        });
        self.repository
            .update(cx, |repository, cx| repository.set_open_file(None, cx));
        let task = cx.background_spawn(async move {
            let text = credentials.client()?.job_log(&remote.slug, job_id)?;
            Ok::<_, GitHubError>(
                text.lines()
                    .map(ryft_github::clean_log_line)
                    .filter(|line| !line.starts_with("##[endgroup]"))
                    .map(|line| SharedString::from(line.to_string()))
                    .collect::<Vec<_>>(),
            )
        });
        self.log_task = cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                let Some(log) = this.log.as_mut().filter(|log| log.job_id == job_id) else {
                    return;
                };
                log.loading = false;
                match result {
                    Ok(lines) => log.lines = Arc::new(lines),
                    Err(error) => log.error = Some(error.to_string().into()),
                }
                cx.notify();
            })
            .log_err();
        });
        cx.notify();
    }

    pub fn close_log(&mut self, cx: &mut Context<Self>) {
        if self.log.take().is_some() {
            self.log_task = Task::ready(());
            cx.notify();
        }
    }

    /// Re-runs (all or only failed jobs) or cancels a run, then refreshes.
    pub fn control_run(&mut self, run_id: u64, control: RunControl, cx: &mut Context<Self>) {
        let (Some(remote), Some(credentials)) = (self.remote.clone(), Credentials::active(cx))
        else {
            return;
        };
        let label: SharedString = self.run(run_id).map_or_else(
            || "the run".into(),
            |run| format!("{} #{}", run.workflow_name(), run.run_number).into(),
        );
        let task = cx.background_spawn(async move {
            let client = credentials.client()?;
            match control {
                RunControl::Rerun => client.rerun(&remote.slug, run_id, false),
                RunControl::RerunFailed => client.rerun(&remote.slug, run_id, true),
                RunControl::Cancel => client.cancel(&remote.slug, run_id),
            }
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                match result {
                    Ok(()) => {
                        let message = match control {
                            RunControl::Cancel => format!("Cancelling {label}"),
                            _ => format!("Re-running {label}"),
                        };
                        cx.emit(GitHubEvent::Notice(message.into()));
                    }
                    Err(error) => cx.emit(GitHubEvent::Failed {
                        title: "GitHub Actions".into(),
                        message: error.to_string().into(),
                    }),
                }
                this.jobs.remove(&run_id);
                this.refresh_feeds(Some(Duration::ZERO), None, cx);
            })
            .log_err();
        })
        .detach();
    }

    /// Creates the pull request, then selects it; failures become a notification.
    pub fn create_pull_request(&mut self, pull_request: NewPullRequest, cx: &mut Context<Self>) {
        let (Some(remote), Some(credentials)) = (self.remote.clone(), Credentials::active(cx))
        else {
            return;
        };
        let task = cx.background_spawn(async move {
            credentials
                .client()?
                .create_pull_request(&remote.slug, &pull_request)
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| match result {
                Ok(created) => {
                    let number = created.number;
                    this.pulls.retain(|pull| pull.number != number);
                    this.pulls.insert(0, created);
                    this.changed(cx);
                    this.repository.update(cx, |repository, cx| {
                        repository.select(Selection::PullRequest(number), cx)
                    });
                    cx.emit(GitHubEvent::Notice(
                        format!("Created pull request #{number}").into(),
                    ));
                }
                Err(error) => cx.emit(GitHubEvent::Failed {
                    title: "Couldn't create the pull request".into(),
                    message: error.to_string().into(),
                }),
            })
            .log_err();
        })
        .detach();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunControl {
    Rerun,
    RerunFailed,
    Cancel,
}

type PickRepository = Box<dyn Fn(&ryft_github::Repository, &mut Window, &mut App)>;

/// Repositories older than this are refreshed when the clone dialog opens.
const REPOSITORIES_MAX_AGE_SECONDS: i64 = 10 * 60;

/// The file a repository list is saved in.
#[derive(Deserialize, Serialize)]
struct SavedRepositories<R> {
    /// Unix seconds.
    fetched_at: i64,
    repositories: R,
}

/// One GitHub account's repositories for the clone dialog. Saved in the cache
/// directory, so the dialog lists them at once, preloaded at launch, and
/// refreshed in the background when older than ten minutes or on request.
pub struct RepositoryList {
    cache_path: PathBuf,
    repositories: Option<Arc<Vec<ryft_github::Repository>>>,
    /// Unix seconds of the last successful fetch.
    fetched_at: i64,
    refreshing: bool,
    error: Option<SharedString>,
    task: Task<()>,
}

impl RepositoryList {
    pub fn is_refreshing(&self) -> bool {
        self.refreshing
    }

    /// Why the last refresh failed; the saved list stays shown.
    pub fn error(&self) -> Option<&SharedString> {
        self.error.as_ref()
    }

    fn is_stale(&self) -> bool {
        chrono::Utc::now().timestamp() - self.fetched_at > REPOSITORIES_MAX_AGE_SECONDS
    }

    /// Reads the saved list the first time, then fetches from GitHub when the
    /// list is stale or `force` is set.
    fn refresh(&mut self, credentials: Credentials, force: bool, cx: &mut Context<Self>) {
        let load_saved = self.repositories.is_none();
        if self.refreshing || !(force || load_saved || self.is_stale()) {
            return;
        }
        self.refreshing = true;
        cx.notify();
        let cache_path = self.cache_path.clone();
        self.task = cx.spawn(async move |this, cx| {
            if load_saved {
                let read_path = cache_path.clone();
                let saved = cx
                    .background_spawn(async move { read_saved_repositories(&read_path) })
                    .await;
                let Ok(fresh) = this.update(cx, |this, cx| {
                    if let Some(saved) = saved {
                        this.repositories = Some(Arc::new(saved.repositories));
                        this.fetched_at = saved.fetched_at;
                    }
                    let fresh = !force && this.repositories.is_some() && !this.is_stale();
                    this.refreshing = !fresh;
                    cx.notify();
                    fresh
                }) else {
                    return;
                };
                if fresh {
                    return;
                }
            }
            let result = cx
                .background_spawn(async move {
                    credentials
                        .client()
                        .and_then(|client| client.repositories())
                })
                .await;
            this.update(cx, |this, cx| {
                this.refreshing = false;
                match result {
                    Ok(repositories) => {
                        let repositories = Arc::new(repositories);
                        let fetched_at = chrono::Utc::now().timestamp();
                        this.repositories = Some(repositories.clone());
                        this.fetched_at = fetched_at;
                        this.error = None;
                        cx.background_spawn(async move {
                            save_repositories(&cache_path, fetched_at, &repositories).log_err();
                        })
                        .detach();
                    }
                    Err(error) => this.error = Some(error.to_string().into()),
                }
                cx.notify();
            })
            .log_err();
        });
    }
}

fn read_saved_repositories(path: &Path) -> Option<SavedRepositories<Vec<ryft_github::Repository>>> {
    // A missing file just means nothing was saved yet.
    let json = std::fs::read(path).ok()?;
    serde_json::from_slice(&json).log_err()
}

fn save_repositories(
    path: &Path,
    fetched_at: i64,
    repositories: &[ryft_github::Repository],
) -> std::io::Result<()> {
    let json = serde_json::to_vec(&SavedRepositories {
        fetched_at,
        repositories,
    })?;
    if let Some(directory) = path.parent() {
        std::fs::create_dir_all(directory)?;
    }
    let partial = path.with_extension("json.partial");
    std::fs::write(&partial, json)?;
    std::fs::rename(&partial, path)
}

/// The active profile's repository list for the clone dialog, fetched again
/// when stale or when `force` is set. `None` without a GitHub account.
pub fn repository_list(force: bool, cx: &mut App) -> Option<Entity<RepositoryList>> {
    let credentials = Credentials::active(cx)?;
    let login = credentials.login().to_string();
    let services = &AppServices::global(cx).github;
    let list = match services.repository_lists.get(&login) {
        Some(list) => list.clone(),
        None => {
            let cache_path = services.repository_directory.join(format!("{login}.json"));
            let list = cx.new(|_| RepositoryList {
                cache_path,
                repositories: None,
                fetched_at: 0,
                refreshing: false,
                error: None,
                task: Task::ready(()),
            });
            cx.global_mut::<AppServices>()
                .github
                .repository_lists
                .insert(login, list.clone());
            list
        }
    };
    list.update(cx, |list, cx| list.refresh(credentials, force, cx));
    Some(list)
}

/// Loads the active profile's repositories ahead of the clone dialog.
pub fn preload_repositories(cx: &mut App) {
    repository_list(false, cx);
}

/// The clone dialog's "Your GitHub repositories" section: the searchable
/// list, a refresh button and why the last refresh failed. Being a view of
/// its own, it redraws when the list refreshes.
pub struct RepositorySection {
    login: String,
    list: Entity<RepositoryList>,
    picker: Entity<ListState<RepositoryPicker>>,
    _list_subscription: Subscription,
}

/// The active profile's repository section, or `None` without a GitHub
/// account.
pub fn repository_section(
    on_pick: impl Fn(&ryft_github::Repository, &mut Window, &mut App) + 'static,
    window: &mut Window,
    cx: &mut App,
) -> Option<Entity<RepositorySection>> {
    let login = Credentials::active(cx)?.login().to_string();
    let list = repository_list(false, cx)?;
    let picker = repository_picker(list.clone(), on_pick, window, cx);
    Some(cx.new(|cx| RepositorySection {
        login,
        _list_subscription: cx.observe(&list, |_, _, cx| cx.notify()),
        list,
        picker,
    }))
}

impl Render for RepositorySection {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let list = self.list.read(cx);
        let refreshing = list.is_refreshing();
        let error = list.error().cloned();
        let theme = cx.theme();
        v_flex()
            .gap_1()
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .text_xs()
                            .child(format!("Your GitHub repositories (@{})", self.login)),
                    )
                    .child(
                        Button::new("clone-refresh-repositories")
                            .ghost()
                            .xsmall()
                            .icon(gpui_kit::assets::IconName::RefreshCw)
                            .loading(refreshing)
                            .disabled(refreshing)
                            .tooltip("Refresh")
                            .on_click(|_, _, cx| {
                                repository_list(true, cx);
                            }),
                    ),
            )
            .child(
                div()
                    .h(px(220.))
                    .border_1()
                    .border_color(theme.border)
                    .rounded(theme.radius)
                    .child(List::new(&self.picker).size_full()),
            )
            .when_some(error, |this, error| {
                this.child(Label::new(error).text_xs().text_color(theme.danger))
            })
    }
}

/// The searchable list of `list`'s repositories, following its refreshes.
fn repository_picker(
    list: Entity<RepositoryList>,
    on_pick: impl Fn(&ryft_github::Repository, &mut Window, &mut App) + 'static,
    window: &mut Window,
    cx: &mut App,
) -> Entity<ListState<RepositoryPicker>> {
    cx.new(|cx| {
        let subscription = cx.observe(&list, |state: &mut ListState<RepositoryPicker>, _, cx| {
            state.delegate_mut().sync(cx);
            cx.notify();
        });
        let mut picker = RepositoryPicker {
            list,
            repositories: Arc::default(),
            matches: Vec::new(),
            selected: None,
            query: String::new(),
            on_pick: Box::new(on_pick),
            _list_subscription: subscription,
        };
        picker.sync(cx);
        ListState::new(picker, window, cx).searchable(true)
    })
}

pub struct RepositoryPicker {
    list: Entity<RepositoryList>,
    repositories: Arc<Vec<ryft_github::Repository>>,
    matches: Vec<usize>,
    selected: Option<usize>,
    query: String,
    on_pick: PickRepository,
    _list_subscription: Subscription,
}

impl RepositoryPicker {
    fn sync(&mut self, cx: &App) {
        let Some(repositories) = self.list.read(cx).repositories.clone() else {
            return;
        };
        if !Arc::ptr_eq(&repositories, &self.repositories) {
            self.repositories = repositories;
            self.apply_query();
        }
    }

    fn apply_query(&mut self) {
        let query = self.query.to_lowercase();
        self.matches = self
            .repositories
            .iter()
            .enumerate()
            .filter(|(_, repository)| {
                query.is_empty()
                    || repository.full_name.to_lowercase().contains(&query)
                    || repository
                        .description
                        .as_deref()
                        .is_some_and(|description| description.to_lowercase().contains(&query))
            })
            .map(|(ix, _)| ix)
            .collect();
        self.selected = None;
    }
}

impl ListDelegate for RepositoryPicker {
    type Item = ListItem;

    fn perform_search(
        &mut self,
        query: &str,
        _: &mut Window,
        cx: &mut Context<gpui_kit::component::list::ListState<Self>>,
    ) -> Task<()> {
        self.query = query.trim().to_string();
        self.apply_query();
        cx.notify();
        Task::ready(())
    }

    fn items_count(&self, _: usize, _: &App) -> usize {
        self.matches.len()
    }

    fn render_item(
        &mut self,
        ix: IndexPath,
        _: &mut Window,
        cx: &mut Context<gpui_kit::component::list::ListState<Self>>,
    ) -> Option<Self::Item> {
        let repository = self.repositories.get(*self.matches.get(ix.row)?)?;
        let icon = if repository.private {
            gpui_kit::assets::IconName::Lock
        } else {
            gpui_kit::assets::IconName::BookMarked
        };
        Some(
            ListItem::new(keyed_id("github-repository", repository.full_name.clone()))
                .selected(self.selected == Some(ix.row))
                .child(
                    h_flex()
                        .w_full()
                        .gap_2()
                        .text_sm()
                        .child(
                            Icon::new(icon)
                                .small()
                                .text_color(cx.theme().muted_foreground),
                        )
                        .child(div().flex_none().child(repository.full_name.clone()))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(repository.description.clone().unwrap_or_default()),
                        ),
                ),
        )
    }

    fn set_selected_index(
        &mut self,
        ix: Option<IndexPath>,
        _: &mut Window,
        cx: &mut Context<gpui_kit::component::list::ListState<Self>>,
    ) {
        self.selected = ix.map(|ix| ix.row);
        cx.notify();
    }

    fn confirm(
        &mut self,
        _: bool,
        window: &mut Window,
        cx: &mut Context<gpui_kit::component::list::ListState<Self>>,
    ) {
        if let Some(repository) = self
            .selected
            .and_then(|selected| self.matches.get(selected))
            .and_then(|ix| self.repositories.get(*ix))
        {
            (self.on_pick)(repository, window, cx);
        }
    }

    /// Only the first load without a saved list; later refreshes keep the
    /// rows shown.
    fn loading(&self, cx: &App) -> bool {
        let list = self.list.read(cx);
        list.refreshing && list.repositories.is_none()
    }
}

pub fn run_label(run: &WorkflowRun) -> SharedString {
    format!("{} #{}", run.workflow_name(), run.run_number).into()
}

pub fn relative_time(timestamp: &str) -> SharedString {
    chrono::DateTime::parse_from_rfc3339(timestamp)
        .map(|time| crate::graph_view::relative_date(time.timestamp()).into())
        .unwrap_or_default()
}

pub fn duration_between(start: Option<&str>, end: Option<&str>) -> Option<SharedString> {
    let start = chrono::DateTime::parse_from_rfc3339(start?).ok()?;
    let end = match end {
        Some(end) => chrono::DateTime::parse_from_rfc3339(end).ok()?,
        None => chrono::Utc::now().fixed_offset(),
    };
    let seconds = (end - start).num_seconds().max(0);
    Some(if seconds < 60 {
        format!("{seconds}s").into()
    } else if seconds < 3600 {
        format!("{}m {}s", seconds / 60, seconds % 60).into()
    } else {
        format!("{}h {}m", seconds / 3600, (seconds % 3600) / 60).into()
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ryft_config::{GitHubAccount, MemorySecretStore, SecretStore, TokenSource};
    use ryft_github::{
        TokenGrant,
        test_support::{MockServer, reply},
    };

    use super::{
        GitHubSignIn, GitHubTokens, duration_between, github_sign_in, renewal_key, store_grant,
        store_https_token, token_key,
    };

    fn octo() -> GitHubAccount {
        GitHubAccount {
            login: "octo".into(),
            user_id: 1,
            name: None,
            avatar_url: String::new(),
            token_source: TokenSource::Keychain,
        }
    }

    fn grant(token: &str, refresh: &str, expires_in: u64) -> TokenGrant {
        TokenGrant {
            access_token: token.into(),
            expires_in: Some(expires_in),
            refresh_token: Some(refresh.into()),
        }
    }

    #[test]
    fn expiring_tokens_are_renewed_before_they_run_out() {
        let server = MockServer::start(|request, _| {
            if request.body.contains("refresh_token=ghr_first") {
                reply(
                    200,
                    r#"{"access_token":"gho_second","expires_in":28800,"refresh_token":"ghr_second","refresh_token_expires_in":15897600}"#,
                )
            } else {
                reply(200, r#"{"error":"bad_refresh_token"}"#)
            }
        })
        .unwrap();
        let secrets = Arc::new(MemorySecretStore::default());
        let tokens = GitHubTokens::new(secrets.clone(), server.endpoints(), None);

        // Five minutes left is inside the renewal margin.
        store_grant(
            &*secrets,
            "work",
            "octo",
            &grant("gho_first", "ghr_first", 300),
        )
        .unwrap();
        assert_eq!(
            tokens.token("work", &octo()).unwrap().as_deref(),
            Some("gho_second")
        );
        assert_eq!(
            secrets.get(&token_key("work", "octo")).unwrap().as_deref(),
            Some("gho_second")
        );
        // The renewed token lasts eight hours, so the next call doesn't renew.
        assert_eq!(
            tokens.token("work", &octo()).unwrap().as_deref(),
            Some("gho_second")
        );
        assert_eq!(server.requests().len(), 1);

        // A rejected refresh token is dropped, and the old token still answers
        // so the rejection shows where it is used.
        store_grant(
            &*secrets,
            "work",
            "octo",
            &grant("gho_old", "ghr_revoked", 60),
        )
        .unwrap();
        assert_eq!(
            tokens.token("work", &octo()).unwrap().as_deref(),
            Some("gho_old")
        );
        assert_eq!(secrets.get(&renewal_key("work", "octo")).unwrap(), None);
        assert_eq!(
            tokens.token("work", &octo()).unwrap().as_deref(),
            Some("gho_old")
        );
        assert_eq!(server.requests().len(), 2);
    }

    #[test]
    fn a_pasted_token_replaces_the_renewal() {
        let secrets = MemorySecretStore::default();
        store_grant(
            &secrets,
            "work",
            "octo",
            &grant("gho_device", "ghr_device", 28800),
        )
        .unwrap();
        assert!(secrets.get(&renewal_key("work", "octo")).unwrap().is_some());
        store_https_token(&secrets, &token_key("work", "octo"), "ghp_pasted").unwrap();
        assert_eq!(secrets.get(&renewal_key("work", "octo")).unwrap(), None);

        let lasting = TokenGrant {
            access_token: "gho_lasting".into(),
            expires_in: None,
            refresh_token: None,
        };
        store_grant(&secrets, "work", "octo", &lasting).unwrap();
        assert_eq!(secrets.get(&renewal_key("work", "octo")).unwrap(), None);
    }

    #[test]
    fn only_https_github_remotes_use_the_sign_in() {
        let profile = ryft_config::Profile {
            github: Some(octo()),
            ..ryft_config::Profile::default()
        };
        for url in [
            "https://github.com/acme/widgets.git",
            "https://octo@github.com/acme/widgets",
        ] {
            assert_eq!(
                github_sign_in(&profile, url),
                Some(GitHubSignIn::SignedIn("octo".into())),
                "{url}"
            );
        }
        for url in [
            "git@github.com:acme/widgets.git",
            "https://gitlab.com/acme/widgets.git",
            "https://github.com.evil.example/acme/widgets",
        ] {
            assert_eq!(github_sign_in(&profile, url), None, "{url}");
        }
        assert_eq!(
            github_sign_in(
                &ryft_config::Profile::default(),
                "https://github.com/acme/widgets"
            ),
            Some(GitHubSignIn::SignedOut)
        );
    }

    #[test]
    fn durations_are_compact() {
        assert_eq!(
            duration_between(Some("2026-11-14T10:00:00Z"), Some("2026-11-14T10:00:42Z")).as_deref(),
            Some("42s")
        );
        assert_eq!(
            duration_between(Some("2026-11-14T10:00:00Z"), Some("2026-11-14T10:03:05Z")).as_deref(),
            Some("3m 5s")
        );
        assert_eq!(
            duration_between(Some("2026-11-14T10:00:00Z"), Some("2026-11-14T12:30:00Z")).as_deref(),
            Some("2h 30m")
        );
        assert_eq!(duration_between(None, None), None);
    }
}
