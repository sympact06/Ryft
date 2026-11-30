#[cfg(any(test, feature = "test-support"))]
pub mod test_support;

use std::{
    collections::HashMap,
    fmt, fs,
    io::Write as _,
    path::Path,
    process::Command,
    sync::{
        Mutex, PoisonError,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use ureq::{Agent, Body, http::Response};

/// Scopes requested at sign-in: repositories (clone, push, pull requests),
/// workflows (Actions re-runs), organizations, the account's email and its
/// SSH and GPG signing keys.
pub const SIGN_IN_SCOPES: &str =
    "repo workflow read:org user:email write:ssh_signing_key write:gpg_key";
pub const GITHUB_HOST: &str = "github.com";
const API_VERSION: &str = "2022-11-28";
/// Pages `get_pages_concurrently` requests at the same time.
const PAGE_WORKERS: usize = 8;

/// A page number and its items, as `get_pages_concurrently` collects them.
type FetchedPage<T> = (usize, Result<Vec<T>, GitHubError>);

const MAX_LOG_BYTES: u64 = 50 * 1024 * 1024;
const MAX_DOWNLOAD_BYTES: u64 = 512 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoints {
    pub api: String,
    pub web: String,
}

impl Default for Endpoints {
    fn default() -> Self {
        Self {
            api: "https://api.github.com".to_string(),
            web: "https://github.com".to_string(),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum GitHubError {
    #[error("GitHub no longer accepts this sign-in. Sign in to GitHub again.")]
    Unauthorized,
    #[error("GitHub's API rate limit is used up. Try again in a few minutes.")]
    RateLimited,
    #[error("{message}")]
    Api { status: u16, message: String },
    #[error("Couldn't reach GitHub: {0}")]
    Network(String),
    #[error("Unexpected response from GitHub: {0}")]
    Decode(String),
    #[error("Couldn't save the download: {0}")]
    Io(String),
    #[error("This GitHub sign-in lacks the {0} permission. Sign in to GitHub again to grant it.")]
    MissingScope(&'static str),
}

/// GitHub hides endpoints a token lacks the scope for behind 403 or 404.
fn require_scope(error: GitHubError, scope: &'static str) -> GitHubError {
    match error {
        GitHubError::Api {
            status: 403 | 404, ..
        } => GitHubError::MissingScope(scope),
        error => error,
    }
}

impl From<ureq::Error> for GitHubError {
    fn from(error: ureq::Error) -> Self {
        GitHubError::Network(error.to_string())
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct ReleaseAsset {
    pub name: String,
    pub browser_download_url: String,
    pub size: u64,
    /// `sha256:<hex>` of the uploaded file. GitHub computes it for uploads
    /// since mid-2025; other servers of this shape may leave it out.
    #[serde(default)]
    pub digest: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct Release {
    pub tag_name: String,
    pub name: Option<String>,
    pub html_url: String,
    pub assets: Vec<ReleaseAsset>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct User {
    pub login: String,
    pub id: u64,
    pub name: Option<String>,
    pub avatar_url: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Account {
    pub login: String,
    #[serde(default)]
    pub avatar_url: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Repository {
    pub full_name: String,
    pub name: String,
    pub owner: Account,
    #[serde(default)]
    pub private: bool,
    #[serde(default)]
    pub fork: bool,
    #[serde(default)]
    pub archived: bool,
    pub description: Option<String>,
    pub clone_url: String,
    pub ssh_url: String,
    pub html_url: String,
    pub default_branch: String,
    pub pushed_at: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct PullRequestRepository {
    pub full_name: String,
    pub clone_url: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct PullRequestRef {
    #[serde(rename = "ref")]
    pub branch: String,
    pub sha: String,
    pub repo: Option<PullRequestRepository>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct PullRequest {
    pub number: u64,
    pub title: String,
    pub state: String,
    #[serde(default)]
    pub draft: bool,
    pub html_url: String,
    pub user: Account,
    pub head: PullRequestRef,
    pub base: PullRequestRef,
    pub body: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub merged_at: Option<String>,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct NewPullRequest {
    pub title: String,
    pub head: String,
    pub base: String,
    pub body: String,
    pub draft: bool,
}

/// One file of a pull request's diff.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct PullRequestFile {
    pub filename: String,
    /// `added`, `removed`, `modified`, `renamed`, `copied`, `changed` or `unchanged`.
    pub status: String,
    #[serde(default)]
    pub previous_filename: Option<String>,
    #[serde(default)]
    pub additions: usize,
    #[serde(default)]
    pub deletions: usize,
    /// The unified diff hunks; GitHub leaves it out for binary and very large files.
    #[serde(default)]
    pub patch: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ReviewEvent {
    Comment,
    Approve,
    RequestChanges,
}

impl ReviewEvent {
    pub fn label(self) -> &'static str {
        match self {
            ReviewEvent::Comment => "Comment",
            ReviewEvent::Approve => "Approve",
            ReviewEvent::RequestChanges => "Request Changes",
        }
    }
}

/// The side of a diff a review comment belongs to: `Left` is the old file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum ReviewSide {
    Left,
    Right,
}

/// A comment on one line, or on the lines from `start_line` to `line`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct NewReviewComment {
    pub path: String,
    pub body: String,
    pub line: u32,
    pub side: ReviewSide,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_line: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_side: Option<ReviewSide>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct NewReview {
    pub commit_id: String,
    pub event: ReviewEvent,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub body: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub comments: Vec<NewReviewComment>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct Label {
    pub name: String,
    /// Hex without `#`.
    #[serde(default)]
    pub color: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct PullRequestLink {
    #[serde(default)]
    pub url: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct Issue {
    pub number: u64,
    pub title: String,
    pub html_url: String,
    pub user: Account,
    #[serde(default)]
    pub labels: Vec<Label>,
    pub body: Option<String>,
    pub created_at: String,
    #[serde(default)]
    pub comments: u64,
    /// Set when the "issue" is really a pull request.
    #[serde(default)]
    pub pull_request: Option<PullRequestLink>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct PullRequestStatus {
    /// `None` while GitHub is still computing it.
    pub mergeable: Option<bool>,
    #[serde(default)]
    pub mergeable_state: String,
    #[serde(default)]
    pub merged: bool,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct Review {
    pub user: Option<Account>,
    pub state: String,
}

/// The latest deciding review (approved, changes requested, dismissed) of
/// each reviewer, in the order they first reviewed.
pub fn review_summary(reviews: &[Review]) -> Vec<(String, String)> {
    let mut latest: Vec<(String, String)> = Vec::new();
    for review in reviews {
        let Some(user) = &review.user else {
            continue;
        };
        if !matches!(
            review.state.as_str(),
            "APPROVED" | "CHANGES_REQUESTED" | "DISMISSED"
        ) {
            continue;
        }
        match latest.iter_mut().find(|(login, _)| *login == user.login) {
            Some(entry) => entry.1 = review.state.clone(),
            None => latest.push((user.login.clone(), review.state.clone())),
        }
    }
    latest
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MergeMethod {
    Merge,
    Squash,
    Rebase,
}

impl MergeMethod {
    fn api_name(self) -> &'static str {
        match self {
            MergeMethod::Merge => "merge",
            MergeMethod::Squash => "squash",
            MergeMethod::Rebase => "rebase",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            MergeMethod::Merge => "Create a merge commit",
            MergeMethod::Squash => "Squash and merge",
            MergeMethod::Rebase => "Rebase and merge",
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct WorkflowRun {
    pub id: u64,
    pub name: Option<String>,
    pub display_title: String,
    pub run_number: u64,
    pub event: String,
    pub status: Option<String>,
    pub conclusion: Option<String>,
    pub head_branch: Option<String>,
    pub head_sha: String,
    pub html_url: String,
    pub created_at: String,
    pub updated_at: String,
    pub run_started_at: Option<String>,
    pub actor: Option<Account>,
}

impl WorkflowRun {
    pub fn state(&self) -> CheckState {
        check_state(self.status.as_deref(), self.conclusion.as_deref())
    }

    pub fn workflow_name(&self) -> &str {
        self.name.as_deref().unwrap_or("Workflow")
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct Step {
    pub name: String,
    pub status: String,
    pub conclusion: Option<String>,
    pub number: u64,
}

impl Step {
    pub fn state(&self) -> CheckState {
        check_state(Some(&self.status), self.conclusion.as_deref())
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct Job {
    pub id: u64,
    pub name: String,
    pub status: String,
    pub conclusion: Option<String>,
    pub started_at: Option<String>,
    pub completed_at: Option<String>,
    pub html_url: Option<String>,
    #[serde(default)]
    pub steps: Vec<Step>,
}

impl Job {
    pub fn state(&self) -> CheckState {
        check_state(Some(&self.status), self.conclusion.as_deref())
    }
}

#[derive(Deserialize)]
struct WorkflowRunsPage {
    workflow_runs: Vec<WorkflowRun>,
}

#[derive(Deserialize)]
struct JobsPage {
    jobs: Vec<Job>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Email {
    pub email: String,
    pub primary: bool,
    pub verified: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct SshSigningKey {
    pub id: u64,
    pub key: String,
    pub title: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct GpgKey {
    pub id: u64,
    pub key_id: String,
    #[serde(default)]
    pub emails: Vec<GpgKeyEmail>,
    #[serde(default)]
    pub subkeys: Vec<GpgSubkey>,
    pub can_sign: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct GpgKeyEmail {
    pub email: String,
    pub verified: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct GpgSubkey {
    pub key_id: String,
}

/// GitHub's verdict on a commit's signature.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct CommitVerification {
    pub verified: bool,
    /// `valid`, `unsigned`, `unknown_key`, `unverified_email`, `bad_email`, …
    pub reason: String,
}

#[derive(Deserialize)]
struct CommitResponse {
    #[serde(default)]
    sha: String,
    commit: CommitData,
}

#[derive(Deserialize)]
struct CommitData {
    verification: CommitVerification,
}

#[derive(Deserialize)]
struct ErrorBody {
    message: Option<String>,
    #[serde(default)]
    errors: Vec<serde_json::Value>,
}

/// The combined state of the checks of a commit, a run, a job or a step.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CheckState {
    Pending,
    Success,
    Failure,
    Neutral,
}

pub fn check_state(status: Option<&str>, conclusion: Option<&str>) -> CheckState {
    if status.is_some_and(|status| status != "completed") {
        return CheckState::Pending;
    }
    match conclusion {
        Some("success") => CheckState::Success,
        Some("failure" | "timed_out" | "startup_failure" | "action_required") => {
            CheckState::Failure
        }
        None => CheckState::Pending,
        Some(_) => CheckState::Neutral,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitChecks {
    pub state: CheckState,
    /// `(workflow name, state)` of the latest run of each workflow.
    pub runs: Vec<(String, CheckState)>,
}

/// Summarizes recent runs per commit: only the newest run of each workflow
/// counts, so a successful re-run hides the failure it replaced.
pub fn commit_checks(runs: &[WorkflowRun]) -> HashMap<String, CommitChecks> {
    let mut latest: HashMap<(&str, &str), &WorkflowRun> = HashMap::new();
    for run in runs {
        let key = (run.head_sha.as_str(), run.workflow_name());
        match latest.get(&key) {
            Some(existing) if existing.id >= run.id => {}
            _ => {
                latest.insert(key, run);
            }
        }
    }
    let mut by_commit: HashMap<String, CommitChecks> = HashMap::new();
    for ((sha, name), run) in latest {
        let entry = by_commit
            .entry(sha.to_string())
            .or_insert_with(|| CommitChecks {
                state: CheckState::Neutral,
                runs: Vec::new(),
            });
        entry.runs.push((name.to_string(), run.state()));
    }
    for checks in by_commit.values_mut() {
        checks.runs.sort();
        let states: Vec<CheckState> = checks.runs.iter().map(|(_, state)| *state).collect();
        checks.state = if states.contains(&CheckState::Failure) {
            CheckState::Failure
        } else if states.contains(&CheckState::Pending) {
            CheckState::Pending
        } else if states.contains(&CheckState::Success) {
            CheckState::Success
        } else {
            CheckState::Neutral
        };
    }
    by_commit
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RepoSlug {
    pub owner: String,
    pub name: String,
}

impl fmt::Display for RepoSlug {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}/{}", self.owner, self.name)
    }
}

/// Splits a git remote URL into its host and `owner/name`. The host may be an
/// SSH alias such as `github-work` from `~/.ssh/config`.
pub fn parse_remote_url(url: &str) -> Option<(String, RepoSlug)> {
    let url = url.trim();
    let (host, path) = if let Some((scheme, rest)) = url.split_once("://") {
        if !matches!(scheme, "https" | "http" | "ssh" | "git") {
            return None;
        }
        let (authority, path) = rest.split_once('/')?;
        let host = authority
            .rsplit_once('@')
            .map_or(authority, |(_, host)| host);
        let host = host.split(':').next().unwrap_or(host);
        (host, path)
    } else {
        let (authority, path) = url.split_once(':')?;
        if authority.contains('/') {
            return None;
        }
        let host = authority
            .rsplit_once('@')
            .map_or(authority, |(_, host)| host);
        (host, path)
    };
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let (owner, name) = path.split_once('/')?;
    if owner.is_empty() || name.is_empty() || name.contains('/') {
        return None;
    }
    Some((
        host.to_lowercase(),
        RepoSlug {
            owner: owner.to_string(),
            name: name.to_string(),
        },
    ))
}

/// The real host behind an SSH alias, from `ssh -G <alias>`.
pub fn resolve_ssh_host(alias: &str) -> Option<String> {
    let mut command = Command::new("ssh");
    command.args(["-G", alias]);
    // Without a hidden console, ssh flashes a console window on Windows.
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        std::os::windows::process::CommandExt::creation_flags(&mut command, CREATE_NO_WINDOW);
    }
    let output = command.output().ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .find_map(|line| line.strip_prefix("hostname "))
        .map(|host| host.trim().to_lowercase())
}

/// The GitHub repository a remote points at, following SSH aliases.
pub fn github_slug(url: &str, resolve_alias: impl Fn(&str) -> Option<String>) -> Option<RepoSlug> {
    let (host, slug) = parse_remote_url(url)?;
    if host == GITHUB_HOST || host == "www.github.com" {
        return Some(slug);
    }
    if url.contains("://") && !url.starts_with("ssh://") {
        return None;
    }
    (resolve_alias(&host).as_deref() == Some(GITHUB_HOST)).then_some(slug)
}

/// The `rel="next"` URL of a GitHub `Link` header.
pub fn next_link(header: &str) -> Option<String> {
    link(header, "next")
}

/// The page number of the `rel="last"` URL of a GitHub `Link` header.
pub fn last_page(header: &str) -> Option<usize> {
    let url = link(header, "last")?;
    let (_, query) = url.split_once('?')?;
    query
        .split('&')
        .find_map(|pair| pair.strip_prefix("page=")?.parse().ok())
}

fn link(header: &str, rel: &str) -> Option<String> {
    let wanted = format!("rel=\"{rel}\"");
    header.split(',').find_map(|part| {
        let (url, params) = part.split_once(';')?;
        params
            .split(';')
            .any(|param| param.trim() == wanted)
            .then(|| {
                url.trim()
                    .trim_start_matches('<')
                    .trim_end_matches('>')
                    .to_string()
            })
    })
}

fn agent() -> Agent {
    Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(30)))
        .user_agent(concat!("Ryft/", env!("CARGO_PKG_VERSION")))
        .build()
        .new_agent()
}

/// Without the global timeout of `agent()`, which would abort large downloads.
fn download_agent() -> Agent {
    Agent::config_builder()
        .http_status_as_error(false)
        .timeout_connect(Some(Duration::from_secs(30)))
        .timeout_recv_response(Some(Duration::from_secs(30)))
        .timeout_per_read(Some(Duration::from_secs(60)))
        .user_agent(concat!("Ryft/", env!("CARGO_PKG_VERSION")))
        .build()
        .new_agent()
}

fn check(response: Response<Body>) -> Result<Response<Body>, GitHubError> {
    let status = response.status().as_u16();
    if (200..300).contains(&status) {
        return Ok(response);
    }
    let rate_limited = response
        .headers()
        .get("x-ratelimit-remaining")
        .is_some_and(|value| value.as_bytes() == b"0");
    let mut response = response;
    let body = response.body_mut().read_json::<ErrorBody>().ok();
    match status {
        401 => Err(GitHubError::Unauthorized),
        403 | 429 if rate_limited => Err(GitHubError::RateLimited),
        _ => {
            let message = body
                .and_then(|body| {
                    let details: Vec<String> = body
                        .errors
                        .iter()
                        .filter_map(|error| error.get("message")?.as_str().map(str::to_string))
                        .collect();
                    body.message.map(|message| {
                        if details.is_empty() {
                            message
                        } else {
                            format!("{message}: {}", details.join("; "))
                        }
                    })
                })
                .unwrap_or_else(|| format!("GitHub returned HTTP {status}"));
            Err(GitHubError::Api { status, message })
        }
    }
}

fn read_json<T: DeserializeOwned>(mut response: Response<Body>) -> Result<T, GitHubError> {
    response
        .body_mut()
        .read_json()
        .map_err(|error| GitHubError::Decode(error.to_string()))
}

/// Downloads a public file such as an avatar.
pub fn download(url: &str) -> Result<Vec<u8>, GitHubError> {
    let mut response = check(agent().get(url).call()?)?;
    Ok(response.body_mut().read_to_vec()?)
}

/// The newest published release of a public repository. A repository without
/// releases answers `GitHubError::Api { status: 404, .. }`.
pub fn latest_release(endpoints: &Endpoints, slug: &RepoSlug) -> Result<Release, GitHubError> {
    get_release(endpoints, slug, "latest")
}

/// The published release tagged `tag` in a public repository, or
/// `GitHubError::Api { status: 404, .. }` when there is none.
pub fn release_by_tag(
    endpoints: &Endpoints,
    slug: &RepoSlug,
    tag: &str,
) -> Result<Release, GitHubError> {
    get_release(endpoints, slug, &format!("tags/{tag}"))
}

fn get_release(
    endpoints: &Endpoints,
    slug: &RepoSlug,
    which: &str,
) -> Result<Release, GitHubError> {
    let response = agent()
        .get(format!(
            "{}/repos/{}/{}/releases/{which}",
            endpoints.api, slug.owner, slug.name
        ))
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", API_VERSION)
        .call()?;
    read_json(check(response)?)
}

/// Streams a public file to `destination` through a `.part` file, reporting
/// the bytes written so far and the total size when the server sends it.
pub fn download_to_file(
    url: &str,
    destination: &Path,
    mut on_progress: impl FnMut(u64, Option<u64>),
) -> Result<(), GitHubError> {
    let mut response = check(download_agent().get(url).call()?)?;
    let total = response.body().content_length();
    let partial = destination.with_extension("part");
    let reader = response
        .body_mut()
        .with_config()
        .limit(MAX_DOWNLOAD_BYTES)
        .reader();
    write_download(reader, &partial, total, &mut on_progress)
        .and_then(|()| fs::rename(&partial, destination))
        .map_err(|error| {
            fs::remove_file(&partial).ok();
            GitHubError::Io(error.to_string())
        })
}

fn write_download(
    mut reader: impl std::io::Read,
    path: &Path,
    total: Option<u64>,
    on_progress: &mut impl FnMut(u64, Option<u64>),
) -> std::io::Result<()> {
    let mut file = fs::File::create(path)?;
    let mut buffer = vec![0; 64 * 1024];
    let mut done = 0;
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        file.write_all(&buffer[..read])?;
        done += read as u64;
        on_progress(done, total);
    }
    file.sync_all()
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct DeviceCode {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub expires_in: u64,
    pub interval: u64,
}

/// A user access token from the device flow or a refresh. Expiring tokens,
/// the default for new OAuth apps, last eight hours and come with a refresh
/// token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TokenGrant {
    pub access_token: String,
    /// Seconds until the access token expires; `None` when it doesn't.
    pub expires_in: Option<u64>,
    pub refresh_token: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DevicePoll {
    Pending,
    /// GitHub asks for a longer interval between polls.
    SlowDown(u64),
    Authorized(TokenGrant),
    Expired,
    Denied,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: Option<String>,
    expires_in: Option<u64>,
    refresh_token: Option<String>,
    error: Option<String>,
    error_description: Option<String>,
    interval: Option<u64>,
}

impl TokenResponse {
    fn grant(&mut self) -> Option<TokenGrant> {
        Some(TokenGrant {
            access_token: self.access_token.take()?,
            expires_in: self.expires_in,
            refresh_token: self.refresh_token.take(),
        })
    }

    fn error(self, fallback: &str) -> GitHubError {
        GitHubError::Api {
            status: 400,
            message: self
                .error_description
                .or(self.error)
                .unwrap_or_else(|| fallback.to_string()),
        }
    }
}

/// Starts GitHub's device flow: the user enters `user_code` at
/// `verification_uri` while Ryft polls for the token.
pub fn request_device_code(
    endpoints: &Endpoints,
    client_id: &str,
    scopes: &str,
) -> Result<DeviceCode, GitHubError> {
    let response = agent()
        .post(format!("{}/login/device/code", endpoints.web))
        .header("Accept", "application/json")
        .send_form([("client_id", client_id), ("scope", scopes)])?;
    read_json(check(response)?)
}

pub fn poll_device_code(
    endpoints: &Endpoints,
    client_id: &str,
    device_code: &str,
) -> Result<DevicePoll, GitHubError> {
    let response = agent()
        .post(format!("{}/login/oauth/access_token", endpoints.web))
        .header("Accept", "application/json")
        .send_form([
            ("client_id", client_id),
            ("device_code", device_code),
            ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
        ])?;
    let mut token: TokenResponse = read_json(check(response)?)?;
    if let Some(grant) = token.grant() {
        return Ok(DevicePoll::Authorized(grant));
    }
    match token.error.as_deref() {
        Some("authorization_pending") => Ok(DevicePoll::Pending),
        Some("slow_down") => Ok(DevicePoll::SlowDown(token.interval.unwrap_or(10))),
        Some("expired_token") => Ok(DevicePoll::Expired),
        Some("access_denied") => Ok(DevicePoll::Denied),
        _ => Err(token.error("GitHub didn't return a token")),
    }
}

/// Trades a refresh token for a new token pair. GitHub rotates both, so the
/// old access and refresh tokens stop working. Tokens from the device flow
/// refresh without the client secret.
pub fn refresh_access_token(
    endpoints: &Endpoints,
    client_id: &str,
    refresh_token: &str,
) -> Result<TokenGrant, GitHubError> {
    let response = agent()
        .post(format!("{}/login/oauth/access_token", endpoints.web))
        .header("Accept", "application/json")
        .send_form([
            ("client_id", client_id),
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
        ])?;
    let mut token: TokenResponse = read_json(check(response)?)?;
    if let Some(grant) = token.grant() {
        return Ok(grant);
    }
    match token.error.as_deref() {
        Some("bad_refresh_token") => Err(GitHubError::Unauthorized),
        _ => Err(token.error("GitHub didn't return a new token")),
    }
}

/// A signed-in GitHub API client. Every call blocks, so run it off the UI thread.
#[derive(Clone)]
pub struct GitHubClient {
    agent: Agent,
    endpoints: Endpoints,
    token: String,
}

impl fmt::Debug for GitHubClient {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("GitHubClient")
            .field("endpoints", &self.endpoints)
            .finish_non_exhaustive()
    }
}

impl GitHubClient {
    pub fn new(endpoints: Endpoints, token: String) -> Self {
        Self {
            agent: agent(),
            endpoints,
            token,
        }
    }

    pub fn endpoints(&self) -> &Endpoints {
        &self.endpoints
    }

    fn url(&self, path: &str) -> String {
        if path.starts_with("http") {
            path.to_string()
        } else {
            format!("{}{path}", self.endpoints.api)
        }
    }

    fn get(&self, path: &str) -> Result<Response<Body>, GitHubError> {
        let response = self
            .agent
            .get(self.url(path))
            .header("Authorization", format!("Bearer {}", self.token))
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", API_VERSION)
            .call()?;
        check(response)
    }

    fn post(
        &self,
        path: &str,
        body: Option<serde_json::Value>,
    ) -> Result<Response<Body>, GitHubError> {
        self.send(WriteMethod::Post, path, body)
    }

    fn send(
        &self,
        method: WriteMethod,
        path: &str,
        body: Option<serde_json::Value>,
    ) -> Result<Response<Body>, GitHubError> {
        let url = self.url(path);
        let request = match method {
            WriteMethod::Post => self.agent.post(url),
            WriteMethod::Put => self.agent.put(url),
            WriteMethod::Patch => self.agent.patch(url),
        }
        .header("Authorization", format!("Bearer {}", self.token))
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", API_VERSION);
        let response = match body {
            Some(body) => request.send_json(body)?,
            None => request.send_empty()?,
        };
        check(response)
    }

    /// Follows `Link: rel="next"` for at most `max_pages` pages.
    fn get_pages<T: DeserializeOwned>(
        &self,
        path: &str,
        max_pages: usize,
    ) -> Result<Vec<T>, GitHubError> {
        let mut items = Vec::new();
        let mut next = Some(self.url(path));
        for _ in 0..max_pages {
            let Some(url) = next.take() else {
                break;
            };
            let response = self.get(&url)?;
            next = response
                .headers()
                .get("link")
                .and_then(|value| value.to_str().ok())
                .and_then(next_link);
            items.extend(read_json::<Vec<T>>(response)?);
        }
        Ok(items)
    }

    /// Like `get_pages`, but requests the pages after the first at the same
    /// time, numbered up to `Link: rel="last"`: GitHub takes about a second
    /// per page of repositories, so following `next` one by one adds up.
    fn get_pages_concurrently<T: DeserializeOwned + Send>(
        &self,
        path: &str,
        max_pages: usize,
    ) -> Result<Vec<T>, GitHubError> {
        let first = self.get(path)?;
        let last = first
            .headers()
            .get("link")
            .and_then(|value| value.to_str().ok())
            .and_then(last_page)
            .unwrap_or(1)
            .min(max_pages);
        let mut items: Vec<T> = read_json(first)?;
        if last < 2 {
            return Ok(items);
        }
        let separator = if path.contains('?') { '&' } else { '?' };
        let next_page = AtomicUsize::new(2);
        let pages: Mutex<Vec<FetchedPage<T>>> = Mutex::default();
        std::thread::scope(|scope| {
            for _ in 0..PAGE_WORKERS.min(last - 1) {
                scope.spawn(|| {
                    loop {
                        let page = next_page.fetch_add(1, Ordering::Relaxed);
                        if page > last {
                            break;
                        }
                        let result = self
                            .get(&format!("{path}{separator}page={page}"))
                            .and_then(read_json::<Vec<T>>);
                        pages
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .push((page, result));
                    }
                });
            }
        });
        let mut pages = pages.into_inner().unwrap_or_else(PoisonError::into_inner);
        pages.sort_by_key(|(page, _)| *page);
        for (_, page) in pages {
            items.extend(page?);
        }
        Ok(items)
    }

    pub fn current_user(&self) -> Result<User, GitHubError> {
        read_json(self.get("/user")?)
    }

    /// The account's emails, or `None` when the token can't read them.
    pub fn emails(&self) -> Result<Option<Vec<Email>>, GitHubError> {
        match self.get("/user/emails") {
            Ok(response) => read_json(response).map(Some),
            Err(GitHubError::Api {
                status: 403 | 404, ..
            }) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// The primary verified email, or `None` when the token can't read emails.
    pub fn primary_email(&self) -> Result<Option<String>, GitHubError> {
        Ok(self.emails()?.and_then(|emails| {
            emails
                .into_iter()
                .find(|email| email.primary && email.verified)
                .map(|email| email.email)
        }))
    }

    pub fn ssh_signing_keys(&self) -> Result<Vec<SshSigningKey>, GitHubError> {
        self.get_pages("/user/ssh_signing_keys?per_page=100", 10)
            .map_err(|error| require_scope(error, "write:ssh_signing_key"))
    }

    pub fn add_ssh_signing_key(
        &self,
        title: &str,
        key: &str,
    ) -> Result<SshSigningKey, GitHubError> {
        self.post(
            "/user/ssh_signing_keys",
            Some(serde_json::json!({ "title": title, "key": key })),
        )
        .and_then(read_json)
        .map_err(|error| require_scope(error, "write:ssh_signing_key"))
    }

    pub fn gpg_keys(&self) -> Result<Vec<GpgKey>, GitHubError> {
        self.get_pages("/user/gpg_keys?per_page=100", 10)
            .map_err(|error| require_scope(error, "write:gpg_key"))
    }

    pub fn add_gpg_key(&self, name: &str, armored_public_key: &str) -> Result<GpgKey, GitHubError> {
        self.post(
            "/user/gpg_keys",
            Some(serde_json::json!({ "name": name, "armored_public_key": armored_public_key })),
        )
        .and_then(read_json)
        .map_err(|error| require_scope(error, "write:gpg_key"))
    }

    /// GitHub's verdict on `sha`'s signature, or `None` when GitHub doesn't
    /// have the commit.
    pub fn commit_verification(
        &self,
        slug: &RepoSlug,
        sha: &str,
    ) -> Result<Option<CommitVerification>, GitHubError> {
        match self.get(&format!("/repos/{slug}/commits/{sha}")) {
            Ok(response) => {
                let commit: CommitResponse = read_json(response)?;
                Ok(Some(commit.commit.verification))
            }
            Err(GitHubError::Api {
                status: 404 | 422, ..
            }) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// The verdicts on the newest 100 commits reachable from `head_sha`, in
    /// one request. Empty when GitHub doesn't have the commit.
    pub fn commit_verifications(
        &self,
        slug: &RepoSlug,
        head_sha: &str,
    ) -> Result<Vec<(String, CommitVerification)>, GitHubError> {
        match self.get(&format!(
            "/repos/{slug}/commits?sha={head_sha}&per_page=100"
        )) {
            Ok(response) => {
                let commits: Vec<CommitResponse> = read_json(response)?;
                Ok(commits
                    .into_iter()
                    .map(|commit| (commit.sha, commit.commit.verification))
                    .collect())
            }
            Err(GitHubError::Api {
                status: 404 | 409 | 422,
                ..
            }) => Ok(Vec::new()),
            Err(error) => Err(error),
        }
    }

    /// Repositories the user owns, collaborates on or reaches through an
    /// organization (at most 1000), most recently pushed first.
    pub fn repositories(&self) -> Result<Vec<Repository>, GitHubError> {
        let mut repositories: Vec<Repository> = self.get_pages_concurrently(
            "/user/repos?per_page=50&sort=pushed&affiliation=owner,collaborator,organization_member",
            20,
        )?;
        // A push while the pages load can move a repository onto a second
        // page; keep its newest copy.
        repositories.sort_by(|a, b| {
            a.full_name
                .cmp(&b.full_name)
                .then_with(|| b.pushed_at.cmp(&a.pushed_at))
        });
        repositories.dedup_by(|later, kept| later.full_name == kept.full_name);
        repositories.sort_by(|a, b| b.pushed_at.cmp(&a.pushed_at));
        Ok(repositories)
    }

    pub fn repository(&self, slug: &RepoSlug) -> Result<Repository, GitHubError> {
        read_json(self.get(&format!("/repos/{slug}"))?)
    }

    pub fn pull_requests(&self, slug: &RepoSlug) -> Result<Vec<PullRequest>, GitHubError> {
        self.get_pages(
            &format!("/repos/{slug}/pulls?state=open&sort=updated&direction=desc&per_page=50"),
            2,
        )
    }

    pub fn create_pull_request(
        &self,
        slug: &RepoSlug,
        pull_request: &NewPullRequest,
    ) -> Result<PullRequest, GitHubError> {
        let body = serde_json::to_value(pull_request)
            .map_err(|error| GitHubError::Decode(error.to_string()))?;
        read_json(self.post(&format!("/repos/{slug}/pulls"), Some(body))?)
    }

    pub fn workflow_runs(&self, slug: &RepoSlug) -> Result<Vec<WorkflowRun>, GitHubError> {
        let page: WorkflowRunsPage =
            read_json(self.get(&format!("/repos/{slug}/actions/runs?per_page=50"))?)?;
        Ok(page.workflow_runs)
    }

    pub fn jobs(&self, slug: &RepoSlug, run_id: u64) -> Result<Vec<Job>, GitHubError> {
        let page: JobsPage = read_json(self.get(&format!(
            "/repos/{slug}/actions/runs/{run_id}/jobs?per_page=100"
        ))?)?;
        Ok(page.jobs)
    }

    /// GitHub answers with a redirect to signed storage; the agent drops the
    /// `Authorization` header when following it.
    pub fn job_log(&self, slug: &RepoSlug, job_id: u64) -> Result<String, GitHubError> {
        let mut response = self.get(&format!("/repos/{slug}/actions/jobs/{job_id}/logs"))?;
        Ok(response
            .body_mut()
            .with_config()
            .limit(MAX_LOG_BYTES)
            .lossy_utf8(true)
            .read_to_string()?)
    }

    pub fn rerun(
        &self,
        slug: &RepoSlug,
        run_id: u64,
        failed_only: bool,
    ) -> Result<(), GitHubError> {
        let action = if failed_only {
            "rerun-failed-jobs"
        } else {
            "rerun"
        };
        self.post(
            &format!("/repos/{slug}/actions/runs/{run_id}/{action}"),
            None,
        )?;
        Ok(())
    }

    pub fn cancel(&self, slug: &RepoSlug, run_id: u64) -> Result<(), GitHubError> {
        self.post(&format!("/repos/{slug}/actions/runs/{run_id}/cancel"), None)?;
        Ok(())
    }

    /// Open issues, newest activity first; pull requests are left out.
    pub fn issues(&self, slug: &RepoSlug) -> Result<Vec<Issue>, GitHubError> {
        let issues: Vec<Issue> = self.get_pages(
            &format!("/repos/{slug}/issues?state=open&sort=updated&direction=desc&per_page=50"),
            1,
        )?;
        Ok(issues
            .into_iter()
            .filter(|issue| issue.pull_request.is_none())
            .collect())
    }

    pub fn pull_request_status(
        &self,
        slug: &RepoSlug,
        number: u64,
    ) -> Result<PullRequestStatus, GitHubError> {
        read_json(self.get(&format!("/repos/{slug}/pulls/{number}"))?)
    }

    pub fn reviews(&self, slug: &RepoSlug, number: u64) -> Result<Vec<Review>, GitHubError> {
        read_json(self.get(&format!(
            "/repos/{slug}/pulls/{number}/reviews?per_page=100"
        ))?)
    }

    pub fn merge_pull_request(
        &self,
        slug: &RepoSlug,
        number: u64,
        method: MergeMethod,
    ) -> Result<(), GitHubError> {
        self.send(
            WriteMethod::Put,
            &format!("/repos/{slug}/pulls/{number}/merge"),
            Some(serde_json::json!({ "merge_method": method.api_name() })),
        )?;
        Ok(())
    }

    pub fn close_pull_request(&self, slug: &RepoSlug, number: u64) -> Result<(), GitHubError> {
        self.send(
            WriteMethod::Patch,
            &format!("/repos/{slug}/pulls/{number}"),
            Some(serde_json::json!({ "state": "closed" })),
        )?;
        Ok(())
    }

    /// The files a pull request changes, up to GitHub's limit of 3000.
    pub fn pull_request_files(
        &self,
        slug: &RepoSlug,
        number: u64,
    ) -> Result<Vec<PullRequestFile>, GitHubError> {
        self.get_pages(
            &format!("/repos/{slug}/pulls/{number}/files?per_page=100"),
            30,
        )
    }

    pub fn submit_review(
        &self,
        slug: &RepoSlug,
        number: u64,
        review: &NewReview,
    ) -> Result<(), GitHubError> {
        let body =
            serde_json::to_value(review).map_err(|error| GitHubError::Decode(error.to_string()))?;
        self.post(&format!("/repos/{slug}/pulls/{number}/reviews"), Some(body))?;
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum WriteMethod {
    Post,
    Put,
    Patch,
}

/// GitHub job logs prefix every line with an ISO timestamp; `##[group]` and
/// `##[endgroup]` mark collapsible sections.
pub fn clean_log_line(line: &str) -> &str {
    let line = line.trim_start_matches('\u{feff}').trim_end_matches('\r');
    match line.split_once(' ') {
        Some((stamp, rest))
            if stamp.len() >= 20
                && stamp.as_bytes().get(4) == Some(&b'-')
                && stamp.ends_with('Z') =>
        {
            rest
        }
        _ => line,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(id: u64, sha: &str, name: &str, status: &str, conclusion: Option<&str>) -> WorkflowRun {
        WorkflowRun {
            id,
            name: Some(name.to_string()),
            display_title: "Title".into(),
            run_number: id,
            event: "push".into(),
            status: Some(status.into()),
            conclusion: conclusion.map(str::to_string),
            head_branch: Some("main".into()),
            head_sha: sha.into(),
            html_url: String::new(),
            created_at: String::new(),
            updated_at: String::new(),
            run_started_at: None,
            actor: None,
        }
    }

    #[test]
    fn remote_urls_are_parsed() {
        let slug = |owner: &str, name: &str| RepoSlug {
            owner: owner.into(),
            name: name.into(),
        };
        for (url, host, expected) in [
            (
                "https://github.com/rust-lang/log.git",
                "github.com",
                slug("rust-lang", "log"),
            ),
            (
                "https://github.com/rust-lang/log",
                "github.com",
                slug("rust-lang", "log"),
            ),
            (
                "https://user@github.com/a/b.git/",
                "github.com",
                slug("a", "b"),
            ),
            ("git@github.com:a/b.git", "github.com", slug("a", "b")),
            ("git@github-work:a/b.git", "github-work", slug("a", "b")),
            (
                "ssh://git@github.com:22/a/b.git",
                "github.com",
                slug("a", "b"),
            ),
        ] {
            assert_eq!(
                parse_remote_url(url),
                Some((host.to_string(), expected)),
                "{url}"
            );
        }
        assert_eq!(parse_remote_url("/tmp/remote.git"), None);
        assert_eq!(parse_remote_url("file:///tmp/a/b.git"), None);
        assert_eq!(parse_remote_url("https://github.com/only-owner"), None);
    }

    #[test]
    fn aliases_resolve_to_github() {
        let resolve = |alias: &str| (alias == "github-work").then(|| GITHUB_HOST.to_string());
        assert!(github_slug("git@github-work:a/b.git", resolve).is_some());
        assert!(github_slug("git@gitlab.com:a/b.git", resolve).is_none());
        assert!(github_slug("https://gitlab.com/a/b.git", resolve).is_none());
        assert!(github_slug("https://github.com/a/b.git", |_| None).is_some());
    }

    #[test]
    fn link_headers_yield_the_next_and_last_page() {
        let header = r#"<https://api.github.com/user/repos?page=2>; rel="next", <https://api.github.com/user/repos?per_page=50&page=5>; rel="last""#;
        assert_eq!(
            next_link(header).as_deref(),
            Some("https://api.github.com/user/repos?page=2")
        );
        assert_eq!(last_page(header), Some(5));
        assert_eq!(next_link(r#"<https://x/?page=1>; rel="prev""#), None);
        assert_eq!(last_page(r#"<https://x/?page=1>; rel="prev""#), None);
    }

    #[test]
    fn states_follow_status_then_conclusion() {
        assert_eq!(check_state(Some("in_progress"), None), CheckState::Pending);
        assert_eq!(check_state(Some("queued"), None), CheckState::Pending);
        assert_eq!(
            check_state(Some("completed"), Some("success")),
            CheckState::Success
        );
        assert_eq!(
            check_state(Some("completed"), Some("timed_out")),
            CheckState::Failure
        );
        assert_eq!(
            check_state(Some("completed"), Some("cancelled")),
            CheckState::Neutral
        );
        assert_eq!(
            check_state(Some("completed"), Some("skipped")),
            CheckState::Neutral
        );
    }

    #[test]
    fn commit_checks_use_the_latest_run_per_workflow() {
        let runs = vec![
            run(1, "aaa", "CI", "completed", Some("failure")),
            run(2, "aaa", "CI", "completed", Some("success")),
            run(3, "aaa", "Lint", "completed", Some("success")),
            run(4, "bbb", "CI", "completed", Some("success")),
            run(5, "bbb", "Lint", "in_progress", None),
            run(6, "ccc", "CI", "completed", Some("failure")),
            run(7, "ccc", "Lint", "queued", None),
        ];
        let checks = commit_checks(&runs);
        assert_eq!(checks["aaa"].state, CheckState::Success);
        assert_eq!(checks["aaa"].runs.len(), 2);
        assert_eq!(checks["bbb"].state, CheckState::Pending);
        assert_eq!(checks["ccc"].state, CheckState::Failure);
    }

    #[test]
    fn log_timestamps_are_removed() {
        assert_eq!(
            clean_log_line("2026-11-14T10:00:00.1234567Z ##[group]Run cargo test\r"),
            "##[group]Run cargo test"
        );
        assert_eq!(clean_log_line("plain line"), "plain line");
        // The first line of a downloaded log starts with a byte-order mark.
        assert_eq!(
            clean_log_line("\u{feff}2026-10-30T21:36:04.1088281Z Current runner version"),
            "Current runner version"
        );
    }

    #[test]
    fn api_payloads_decode() {
        let runs: WorkflowRunsPage = serde_json::from_str(
            r#"{"total_count":1,"workflow_runs":[{"id":7,"name":"CI","display_title":"Fix","run_number":3,"event":"push","status":"completed","conclusion":"success","head_branch":"main","head_sha":"abc","html_url":"https://github.com/a/b/actions/runs/7","created_at":"2026-11-14T10:00:00Z","updated_at":"2026-11-14T10:05:00Z","run_started_at":"2026-11-14T10:00:01Z","actor":{"login":"octo","avatar_url":"https://avatars/1"},"extra":true}]}"#,
        )
        .unwrap();
        assert_eq!(runs.workflow_runs[0].state(), CheckState::Success);
        let pull: PullRequest = serde_json::from_str(
            r#"{"number":5,"title":"Add x","state":"open","draft":true,"html_url":"u","user":{"login":"octo","avatar_url":"a"},"head":{"ref":"feature","sha":"abc","repo":{"full_name":"fork/b","clone_url":"https://github.com/fork/b.git"}},"base":{"ref":"main","sha":"def","repo":{"full_name":"a/b","clone_url":"https://github.com/a/b.git"}},"body":null,"created_at":"c","updated_at":"u","merged_at":null}"#,
        )
        .unwrap();
        assert_eq!(pull.head.branch, "feature");
        assert!(pull.draft);
    }
}
