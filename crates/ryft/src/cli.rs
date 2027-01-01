//! The `ryft` command line. `ryft commit`, `ryft push` and the other
//! commands ask the running app over loopback TCP, so every change runs with
//! the profile, signing, credentials and undo of the app. Coding agents use
//! the same commands; the app asks the user to approve their requests, unless
//! the user allowed them without asking.
//!
//! The app writes `<config>/cli/endpoint.json` with its address and a token
//! that changes every launch. Each connection carries one JSON request line
//! and gets one JSON response line, which may take as long as an approval.

use std::{
    io::{self, BufRead as _, BufReader, IsTerminal as _, Read as _, Write as _},
    net::{SocketAddr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Command, ExitCode, Stdio},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize, de::DeserializeOwned};

pub const PROTOCOL_VERSION: u32 = 1;
/// How long a connection may take to send its request.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// Commit messages are the largest field; anything longer isn't one.
const MAX_REQUEST_BYTES: u64 = 256 * 1024;
/// Connections served at once; each may wait on an approval.
const MAX_CONNECTIONS: usize = 16;
/// How long the command waits for Ryft it started to answer.
const LAUNCH_TIMEOUT: Duration = Duration::from_secs(20);

/// Where the running app publishes its address and token.
pub fn endpoint_path(config_dir: &Path) -> PathBuf {
    config_dir.join("cli").join("endpoint.json")
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Endpoint {
    pub version: u32,
    pub addr: SocketAddr,
    pub token: String,
    pub pid: u32,
}

/// Who sent a request. The agent's name is what it says it is: Ryft can't
/// verify it, and shows it that way.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Caller {
    Terminal,
    Agent { name: String },
}

impl Caller {
    pub fn display_name(&self) -> String {
        match self {
            Caller::Terminal => "The terminal".to_string(),
            Caller::Agent { name } => agent_display_name(name),
        }
    }
}

/// The names agents usually pass, as their makers write them.
pub fn agent_display_name(name: &str) -> String {
    match name.trim().to_ascii_lowercase().as_str() {
        "" => "An agent".to_string(),
        "claude" => "Claude Code".to_string(),
        "gemini" => "Gemini CLI".to_string(),
        "copilot" => "GitHub Copilot".to_string(),
        "kiro-cli" => "Kiro".to_string(),
        "kilocode" | "kilo-code" => "Kilo Code".to_string(),
        "roo-code" => "Roo Code".to_string(),
        "factory" => "Droid".to_string(),
        id => match crate::cli_install::AGENTS
            .iter()
            .find(|agent| agent.id == id)
        {
            Some(agent) => agent.name.to_string(),
            None => name.trim().to_string(),
        },
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "method", content = "params", rename_all = "snake_case")]
pub enum Call {
    Status {
        repo: Option<PathBuf>,
    },
    /// Commits what is staged, like the commit form.
    Commit {
        repo: PathBuf,
        message: String,
        /// A profile name from `--profile`; agents' are a suggestion.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile: Option<String>,
    },
    /// Pushes `branch` (HEAD's branch when `None`) to its upstream, or to
    /// `remote` and sets it as the upstream.
    Push {
        repo: PathBuf,
        remote: Option<String>,
        branch: Option<String>,
        force_with_lease: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile: Option<String>,
    },
    Open {
        repo: Option<PathBuf>,
    },
    Profiles,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    pub v: u32,
    pub token: String,
    pub caller: Caller,
    #[serde(flatten)]
    pub call: Call,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Response {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<Failure>,
}

impl Response {
    pub fn success(result: impl Serialize) -> Response {
        match serde_json::to_value(result) {
            Ok(result) => Response {
                ok: true,
                result: Some(result),
                error: None,
            },
            Err(error) => Response::failure(Failure::new(ErrorCode::Failed, error.to_string())),
        }
    }

    pub fn failure(failure: Failure) -> Response {
        Response {
            ok: false,
            result: None,
            error: Some(failure),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Failure {
    pub code: ErrorCode,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<String>,
}

impl Failure {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Failure {
        Failure {
            code,
            message: message.into(),
            details: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// Ryft isn't running and couldn't be started.
    NotRunning,
    /// Coding agents are turned off in Settings.
    Disabled,
    /// Setup isn't finished, Ryft is locked, git wasn't found or no window
    /// is open.
    NotReady,
    NotARepository,
    /// Another operation runs in the repository.
    Busy,
    NothingStaged,
    Declined,
    Timeout,
    /// The repository changed between the approval and the operation.
    Changed,
    /// The remote refused the push: it has commits this branch lacks.
    Rejected,
    /// Ryft can't tell which profile the repository belongs to.
    ProfileRequired,
    Failed,
    Usage,
}

impl ErrorCode {
    /// The exit status for this error, which agents read to decide whether
    /// to retry (busy, changed), stop (declined) or tell the user.
    pub fn exit_code(self) -> u8 {
        match self {
            ErrorCode::NotARepository
            | ErrorCode::NothingStaged
            | ErrorCode::Rejected
            | ErrorCode::Failed => 1,
            ErrorCode::Declined | ErrorCode::Timeout => 2,
            ErrorCode::NotRunning | ErrorCode::Disabled | ErrorCode::NotReady => 3,
            ErrorCode::Busy => 4,
            ErrorCode::Changed => 5,
            ErrorCode::ProfileRequired => 6,
            ErrorCode::Usage => 64,
        }
    }
}

/// How a change was allowed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Approval {
    /// Typed in a terminal, so no approval was asked.
    Terminal,
    /// Approved in Ryft's dialog.
    Dialog,
    /// The user allowed it without asking: this agent in this repository
    /// until Ryft quits, or every agent with the setting.
    Trusted,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileInfo {
    pub name: String,
    pub email: String,
    /// `ssh`, `openpgp` or `x509` when the profile signs commits.
    pub signing: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoStatus {
    pub path: PathBuf,
    pub branch: Option<String>,
    pub head: Option<String>,
    pub upstream: Option<String>,
    pub ahead: usize,
    pub behind: usize,
    pub staged: usize,
    pub unstaged: usize,
    pub conflicted: usize,
    /// The operation running in Ryft's tab for it, such as "Push".
    pub operation: Option<String>,
    /// The profile `ryft commit` and `ryft push` use here, and why.
    pub profile: Option<ProfileInfo>,
    pub profile_reason: Option<crate::cli_profile::ProfileReason>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusResult {
    pub version: String,
    pub agents_enabled: bool,
    pub profile: ProfileInfo,
    pub repo: Option<RepoStatus>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitResult {
    pub sha: String,
    pub branch: Option<String>,
    pub author: String,
    pub profile: String,
    /// Why Ryft picked the profile, when nobody chose it in a dialog.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_reason: Option<crate::cli_profile::ProfileReason>,
    /// The signature's format, `None` when the commit isn't signed.
    pub signature: Option<String>,
    pub approval: Approval,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushResult {
    pub remote: String,
    pub branch: String,
    pub remote_branch: String,
    /// The commit now on the remote branch.
    pub pushed: String,
    /// Commits the remote branch didn't have, when Ryft could count them.
    pub commits: Option<usize>,
    pub set_upstream: bool,
    pub forced: bool,
    pub up_to_date: bool,
    pub profile: String,
    pub approval: Option<Approval>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileEntry {
    pub name: String,
    pub email: String,
    pub active: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfilesResult {
    pub profiles: Vec<ProfileEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenResult {
    pub opened: Option<PathBuf>,
}

/// A request the app should answer through `reply`.
pub struct Incoming {
    pub caller: Caller,
    pub call: Call,
    pub reply: smol::channel::Sender<Response>,
}

/// Accepts command line requests for the app and publishes the endpoint.
pub struct CliServer {
    endpoint_path: PathBuf,
    endpoint: Endpoint,
}

impl CliServer {
    pub fn start(config_dir: &Path) -> io::Result<(CliServer, smol::channel::Receiver<Incoming>)> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let endpoint = Endpoint {
            version: PROTOCOL_VERSION,
            addr: listener.local_addr()?,
            token: format!(
                "{}{}",
                uuid::Uuid::new_v4().simple(),
                uuid::Uuid::new_v4().simple()
            ),
            pid: std::process::id(),
        };
        let endpoint_path = endpoint_path(config_dir);
        write_endpoint(&endpoint_path, &endpoint)?;
        let (sender, receiver) = smol::channel::unbounded();
        let token: Arc<str> = endpoint.token.clone().into();
        let connections = Arc::new(AtomicUsize::new(0));
        std::thread::Builder::new()
            .name("ryft-cli".into())
            .spawn(move || {
                for stream in listener.incoming() {
                    let stream = match stream {
                        Ok(stream) => stream,
                        Err(error) => {
                            tracing::warn!("command line accept failed: {error}");
                            continue;
                        }
                    };
                    if connections.fetch_add(1, Ordering::SeqCst) >= MAX_CONNECTIONS {
                        connections.fetch_sub(1, Ordering::SeqCst);
                        tracing::warn!("command line refused a connection: too many at once");
                        continue;
                    }
                    let (sender, token, count) =
                        (sender.clone(), token.clone(), connections.clone());
                    let spawned = std::thread::Builder::new()
                        .name("ryft-cli-connection".into())
                        .spawn(move || {
                            if let Err(error) = serve_connection(stream, &token, &sender) {
                                tracing::debug!("command line connection failed: {error}");
                            }
                            count.fetch_sub(1, Ordering::SeqCst);
                        });
                    if let Err(error) = spawned {
                        connections.fetch_sub(1, Ordering::SeqCst);
                        tracing::warn!("couldn't start command line connection thread: {error}");
                    }
                }
            })?;
        Ok((
            CliServer {
                endpoint_path,
                endpoint,
            },
            receiver,
        ))
    }

    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    /// Removes the endpoint file, unless another Ryft has replaced it.
    pub fn remove_endpoint(&self) {
        if read_endpoint(&self.endpoint_path).is_some_and(|current| current == self.endpoint) {
            std::fs::remove_file(&self.endpoint_path).ok();
        }
    }
}

/// Written atomically and readable only by the user, so only their own
/// programs learn the token.
fn write_endpoint(path: &Path, endpoint: &Endpoint) -> io::Result<()> {
    let directory = path
        .parent()
        .ok_or_else(|| io::Error::other("the endpoint path has no folder"))?;
    std::fs::create_dir_all(directory)?;
    let temporary = directory.join(format!(".endpoint-{}.tmp", std::process::id()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&temporary)?;
    file.write_all(&serde_json::to_vec(endpoint).map_err(io::Error::other)?)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&temporary, path)
}

fn read_endpoint(path: &Path) -> Option<Endpoint> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

fn serve_connection(
    stream: TcpStream,
    token: &str,
    sender: &smol::channel::Sender<Incoming>,
) -> io::Result<()> {
    stream.set_read_timeout(Some(REQUEST_TIMEOUT))?;
    let mut reader = BufReader::new(stream.try_clone()?.take(MAX_REQUEST_BYTES));
    let mut line = String::new();
    reader.read_line(&mut line)?;
    if !line.ends_with('\n') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "request too long or incomplete",
        ));
    }
    // Without the token nothing is answered, not even an error.
    let value: serde_json::Value = serde_json::from_str(line.trim())
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    if value.get("token").and_then(|token| token.as_str()) != Some(token) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "wrong token",
        ));
    }
    let response = match serde_json::from_value::<Request>(value) {
        Ok(request) if request.v == PROTOCOL_VERSION => {
            let (reply, replies) = smol::channel::bounded(1);
            sender
                .send_blocking(Incoming {
                    caller: request.caller,
                    call: request.call,
                    reply,
                })
                .map_err(|_| io::Error::other("Ryft is quitting"))?;
            replies.recv_blocking().unwrap_or_else(|_| {
                Response::failure(Failure::new(
                    ErrorCode::Failed,
                    "Ryft stopped before answering",
                ))
            })
        }
        Ok(request) => Response::failure(Failure::new(
            ErrorCode::Usage,
            format!(
                "This Ryft speaks version {PROTOCOL_VERSION} of the command protocol, not {}. Update the ryft command and Ryft to the same version.",
                request.v
            ),
        )),
        Err(error) => Response::failure(Failure::new(ErrorCode::Usage, error.to_string())),
    };
    let mut stream = stream;
    let mut text = serde_json::to_string(&response).map_err(io::Error::other)?;
    text.push('\n');
    stream.write_all(text.as_bytes())?;
    stream.flush()
}

const USAGE: &str = "\
Usage: ryft <command> [options]

Commit and push through Ryft, with the profile, signing and accounts you set
up there. Ryft must be running; commit, push and open start it if it isn't.

Commands:
  status            Show the profile Ryft uses and the repository's state
  commit            Commit the staged changes
      -m <message>    The message; repeat for more paragraphs
      -F <file>       Read the message from a file, or stdin with -F -
      --profile <p>   Commit as this Ryft profile instead of the one Ryft
                      picks for the repository
  push              Push the current branch to its upstream
      --remote <r>    Push to this remote and set it as the upstream
      --branch <b>    Push this branch instead of the current one
      --force-with-lease
                      Replace the remote branch; always asks in Ryft
      --profile <p>   Push with this profile's accounts and SSH key
  open [path]       Show the repository in Ryft
  profile list      List Ryft's profiles

Options:
  --repo <path>     The repository (default: the current folder)
  --agent <name>    The coding agent running the command, such as codex
  --json            Print Ryft's answer as JSON

Changes requested by coding agents wait for your approval in Ryft, unless
Settings → Command Line allows them without asking.
Exit status: 0 done, 1 failed, 2 declined, 3 Ryft unavailable, 4 busy,
5 changed since approval, 6 pass --profile.
";

/// Runs `ryft <command>` when the first argument names one, and returns
/// `None` for anything else, which Ryft opens as a path.
pub fn run(arguments: &[String]) -> Option<ExitCode> {
    let command = arguments.get(1)?.as_str();
    if !matches!(
        command,
        "status" | "commit" | "push" | "open" | "profile" | "help" | "--help" | "-h"
    ) {
        return None;
    }
    let options = match parse(&arguments[2..], command) {
        Ok(Parsed::Help) => {
            print!("{USAGE}");
            return Some(ExitCode::SUCCESS);
        }
        Ok(Parsed::Command(options)) => options,
        Err(message) => {
            eprintln!("ryft: {message}\n\n{USAGE}");
            return Some(ExitCode::from(ErrorCode::Usage.exit_code()));
        }
    };
    let launch = matches!(
        options.call,
        Call::Commit { .. } | Call::Push { .. } | Call::Open { .. }
    ) && std::env::var_os("RYFT_CLI_NO_LAUNCH").is_none();
    let response = send(&options.caller, &options.call, launch).unwrap_or_else(Response::failure);
    Some(report(&options, &response))
}

struct Options {
    caller: Caller,
    call: Call,
    json: bool,
}

enum Parsed {
    Help,
    Command(Options),
}

fn parse(arguments: &[String], command: &str) -> Result<Parsed, String> {
    if matches!(command, "help" | "--help" | "-h") {
        return Ok(Parsed::Help);
    }
    let mut repo = None;
    let mut agent = None;
    let mut json = false;
    let mut messages = Vec::new();
    let mut message_file = None;
    let mut remote = None;
    let mut branch = None;
    let mut force_with_lease = false;
    let mut profile = None;
    let mut positional = Vec::new();
    let mut arguments = arguments.iter();
    while let Some(argument) = arguments.next() {
        let mut value = |name: &str| {
            arguments
                .next()
                .cloned()
                .ok_or_else(|| format!("{name} needs a value"))
        };
        match argument.as_str() {
            "-h" | "--help" => return Ok(Parsed::Help),
            "--json" => json = true,
            "--repo" => repo = Some(PathBuf::from(value("--repo")?)),
            "--agent" => agent = Some(value("--agent")?),
            "-m" | "--message" if command == "commit" => messages.push(value("-m")?),
            "-F" | "--file" if command == "commit" => message_file = Some(value("-F")?),
            "--remote" if command == "push" => remote = Some(value("--remote")?),
            "--branch" if command == "push" => branch = Some(value("--branch")?),
            "--force-with-lease" if command == "push" => force_with_lease = true,
            "--profile" if matches!(command, "commit" | "push") => {
                profile = Some(value("--profile")?)
            }
            other if other.starts_with('-') && other != "-" => {
                return Err(format!("unknown option {other} for ryft {command}"));
            }
            other => positional.push(other.to_string()),
        }
    }
    if command == "open"
        && let [path] = positional.as_slice()
    {
        repo = Some(PathBuf::from(path));
    }
    let current_repo = || -> Result<PathBuf, String> {
        let path = match &repo {
            Some(path) => path.clone(),
            None => std::env::current_dir().map_err(|error| error.to_string())?,
        };
        Ok(std::fs::canonicalize(&path).unwrap_or(path))
    };
    let call = match command {
        "status" => Call::Status {
            repo: Some(current_repo()?),
        },
        "commit" => {
            let message = match (message_file, messages.is_empty()) {
                (Some(_), false) => return Err("use either -m or -F, not both".into()),
                (Some(file), true) => read_message(&file)?,
                (None, false) => messages.join("\n\n"),
                (None, true) => return Err("ryft commit needs a message: -m or -F".into()),
            };
            if message.trim().is_empty() {
                return Err("the commit message is empty".into());
            }
            Call::Commit {
                repo: current_repo()?,
                message,
                profile,
            }
        }
        "push" => Call::Push {
            repo: current_repo()?,
            remote,
            branch,
            force_with_lease,
            profile,
        },
        "open" => Call::Open {
            repo: Some(current_repo()?),
        },
        "profile" => match positional.first().map(String::as_str) {
            Some("list") | None => Call::Profiles,
            Some(other) => return Err(format!("unknown command ryft profile {other}")),
        },
        _ => return Err(format!("unknown command {command}")),
    };
    if command != "open" && command != "profile" && !positional.is_empty() {
        return Err(format!("unexpected argument {}", positional[0]));
    }
    Ok(Parsed::Command(Options {
        caller: caller(agent),
        call,
        json,
    }))
}

fn read_message(file: &str) -> Result<String, String> {
    if file == "-" {
        let mut message = String::new();
        io::stdin()
            .read_to_string(&mut message)
            .map_err(|error| format!("couldn't read the message from stdin: {error}"))?;
        return Ok(message);
    }
    std::fs::read_to_string(file).map_err(|error| format!("couldn't read {file}: {error}"))
}

/// A named agent, or else a command without a terminal, counts as an agent:
/// when in doubt, Ryft asks.
fn caller(agent: Option<String>) -> Caller {
    let named = agent
        .or_else(|| std::env::var("RYFT_AGENT").ok())
        .filter(|name| !name.trim().is_empty())
        .or_else(|| {
            (std::env::var("CLAUDECODE").as_deref() == Ok("1")).then(|| "claude-code".into())
        });
    match named {
        Some(name) => Caller::Agent { name },
        None if io::stdin().is_terminal() || io::stderr().is_terminal() => Caller::Terminal,
        None => Caller::Agent {
            name: String::new(),
        },
    }
}

fn not_running() -> Failure {
    Failure::new(
        ErrorCode::NotRunning,
        "Ryft isn't running. Open Ryft and try again.",
    )
}

/// Asks a running Ryft to show `path` (or just come forward). False when
/// no Ryft answers, so this launch should start the app itself.
pub fn open_in_running_app(path: Option<PathBuf>) -> bool {
    send(&Caller::Terminal, &Call::Open { repo: path }, false).is_ok()
}

/// Sends `call` to the running app, starting Ryft first when `launch` is set.
pub fn send(caller: &Caller, call: &Call, launch: bool) -> Result<Response, Failure> {
    let config_dir = ryft_config::ConfigStore::open_default()
        .map_err(|error| Failure::new(ErrorCode::NotRunning, error.to_string()))?
        .directory()
        .to_path_buf();
    let path = endpoint_path(&config_dir);
    let stream = match connect(&path) {
        Some(connection) => connection,
        None if launch => {
            launch_app().map_err(|error| {
                Failure::new(
                    ErrorCode::NotRunning,
                    format!("Ryft isn't running and couldn't be started: {error}"),
                )
            })?;
            let started = Instant::now();
            loop {
                if let Some(connection) = connect(&path) {
                    break connection;
                }
                if started.elapsed() > LAUNCH_TIMEOUT {
                    return Err(not_running());
                }
                std::thread::sleep(Duration::from_millis(200));
            }
        }
        None => return Err(not_running()),
    };
    let (mut stream, token) = stream;
    // Only changes wait on the user; anything else answers at once, and a
    // stale endpoint whose port another program took mustn't hang.
    if !matches!(call, Call::Commit { .. } | Call::Push { .. }) {
        stream.set_read_timeout(Some(Duration::from_secs(15))).ok();
    }
    let request = Request {
        v: PROTOCOL_VERSION,
        token,
        caller: caller.clone(),
        call: call.clone(),
    };
    let mut line = serde_json::to_string(&request)
        .map_err(|error| Failure::new(ErrorCode::Failed, error.to_string()))?;
    line.push('\n');
    let lost = |error: io::Error| {
        Failure::new(
            ErrorCode::Failed,
            format!("Lost the connection to Ryft: {error}"),
        )
    };
    stream.write_all(line.as_bytes()).map_err(lost)?;
    let mut answer = String::new();
    BufReader::new(stream)
        .read_line(&mut answer)
        .map_err(lost)?;
    if answer.is_empty() {
        return Err(Failure::new(
            ErrorCode::NotRunning,
            "Ryft didn't answer. Quit and reopen Ryft, then try again.",
        ));
    }
    serde_json::from_str(answer.trim())
        .map_err(|error| Failure::new(ErrorCode::Failed, format!("Unreadable answer: {error}")))
}

fn connect(path: &Path) -> Option<(TcpStream, String)> {
    let endpoint = read_endpoint(path)?;
    let stream = TcpStream::connect_timeout(&endpoint.addr, Duration::from_secs(2)).ok()?;
    Some((stream, endpoint.token))
}

/// The Ryft app: this executable, or for the Windows console command in
/// `bin\ryft.exe` the app next to that folder.
fn app_executable() -> io::Result<PathBuf> {
    let executable = std::fs::canonicalize(std::env::current_exe()?)?;
    let app = executable
        .parent()
        .filter(|folder| folder.file_name().is_some_and(|name| name == "bin"))
        .and_then(Path::parent)
        .map(|folder| folder.join(if cfg!(windows) { "ryft.exe" } else { "ryft" }))
        .filter(|app| app.exists());
    Ok(app.unwrap_or(executable))
}

/// Opens Ryft with `arguments`, such as a repository path, for the console
/// command when it isn't given a command.
pub fn open_app(arguments: &[String]) -> ExitCode {
    let mut command = match app_executable() {
        Ok(app) => Command::new(app),
        Err(error) => {
            eprintln!("ryft: couldn't find Ryft: {error}");
            return ExitCode::FAILURE;
        }
    };
    command
        .args(arguments)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    match command.spawn() {
        Ok(_) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("ryft: couldn't start Ryft: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Starts Ryft the way the user would, without waiting for it to quit.
fn launch_app() -> io::Result<()> {
    let executable = app_executable()?;
    if cfg!(target_os = "macos")
        && let Some(bundle) = executable
            .ancestors()
            .find(|path| path.extension().is_some_and(|extension| extension == "app"))
    {
        // -g keeps the app in the background; --background keeps its
        // window hidden until a request needs the user.
        let status = Command::new("open")
            .arg("-g")
            .arg("-a")
            .arg(bundle)
            .args(["--args", "--background"])
            .status()?;
        return if status.success() {
            Ok(())
        } else {
            Err(io::Error::other(format!("open exited with {status}")))
        };
    }
    let mut command = Command::new(executable);
    command
        .arg("--background")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // Its own process group, so stopping the agent's shell doesn't quit it.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    command.spawn().map(drop)
}

fn report(options: &Options, response: &Response) -> ExitCode {
    let code = response
        .error
        .as_ref()
        .map_or(0, |error| error.code.exit_code());
    if options.json {
        match serde_json::to_string_pretty(response) {
            Ok(text) => println!("{text}"),
            Err(error) => eprintln!("ryft: {error}"),
        }
        return ExitCode::from(code);
    }
    if let Some(error) = &response.error {
        eprintln!("ryft: {}", error.message);
        if let Some(details) = error
            .details
            .as_deref()
            .filter(|details| !details.is_empty())
        {
            eprintln!("{}", details.trim_end());
        }
        return ExitCode::from(code);
    }
    let result = response.result.clone().unwrap_or_default();
    let text = match &options.call {
        Call::Status { .. } => parsed(result).map(describe_status),
        Call::Commit { .. } => parsed(result).map(|result: CommitResult| {
            let signature = match &result.signature {
                Some(format) => format!("signed, {format}"),
                None => "not signed".to_string(),
            };
            let branch = result
                .branch
                .map(|branch| format!(" on {branch}"))
                .unwrap_or_default();
            let profile = match result.profile_reason {
                Some(reason) if reason.is_signal() => {
                    format!(", profile {}: {}", result.profile, reason.describe())
                }
                _ => format!(", profile {}", result.profile),
            };
            format!(
                "Committed {}{branch} as {} ({signature}{profile})",
                short(&result.sha),
                result.author
            )
        }),
        Call::Push { .. } => parsed(result).map(|result: PushResult| {
            let target = format!("{}/{}", result.remote, result.remote_branch);
            if result.up_to_date {
                format!("{target} is already up to date")
            } else {
                let what = match result.commits {
                    Some(1) => "1 commit".to_string(),
                    Some(count) => format!("{count} commits"),
                    None => short(&result.pushed).to_string(),
                };
                let verb = if result.forced {
                    "Force pushed"
                } else {
                    "Pushed"
                };
                let upstream = if result.set_upstream {
                    " and set it as the upstream"
                } else {
                    ""
                };
                format!("{verb} {what} to {target}{upstream}")
            }
        }),
        Call::Open { .. } => parsed(result).map(|result: OpenResult| match result.opened {
            Some(path) => format!("Opened {} in Ryft", path.display()),
            None => "Brought Ryft to the front".to_string(),
        }),
        Call::Profiles => parsed(result).map(|result: ProfilesResult| {
            result
                .profiles
                .iter()
                .map(|profile| {
                    let marker = if profile.active { "*" } else { " " };
                    format!("{marker} {} <{}>", profile.name, profile.email)
                })
                .collect::<Vec<_>>()
                .join("\n")
        }),
    };
    match text {
        Ok(text) => {
            println!("{text}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("ryft: unreadable answer from Ryft: {error}");
            ExitCode::from(ErrorCode::Failed.exit_code())
        }
    }
}

fn parsed<T: DeserializeOwned>(value: serde_json::Value) -> Result<T, serde_json::Error> {
    serde_json::from_value(value)
}

fn short(sha: &str) -> &str {
    sha.get(..7).unwrap_or(sha)
}

fn describe_status(status: StatusResult) -> String {
    let signing = match &status.profile.signing {
        Some(format) => format!("signs with {format}"),
        None => "doesn't sign".to_string(),
    };
    let mut lines = vec![format!(
        "Active profile: {} <{}>, {signing}",
        status.profile.name, status.profile.email
    )];
    if let Some(repo) = status.repo {
        let branch = repo.branch.unwrap_or_else(|| "detached HEAD".into());
        let upstream = match repo.upstream {
            Some(upstream) => format!(
                " → {upstream} ({} ahead, {} behind)",
                repo.ahead, repo.behind
            ),
            None => ", no upstream".to_string(),
        };
        lines.push(format!("Repository: {}", repo.path.display()));
        if let Some(profile) = &repo.profile
            && profile.name != status.profile.name
        {
            let why = repo
                .profile_reason
                .map(|reason| format!(" ({})", reason.describe()))
                .unwrap_or_default();
            lines.push(format!(
                "Commits here use: {} <{}>{why}",
                profile.name, profile.email
            ));
        }
        lines.push(format!("Branch: {branch}{upstream}"));
        lines.push(format!(
            "Changes: {} staged, {} unstaged{}",
            repo.staged,
            repo.unstaged,
            if repo.conflicted > 0 {
                format!(", {} conflicted", repo.conflicted)
            } else {
                String::new()
            }
        ));
        if let Some(operation) = repo.operation {
            lines.push(format!("Running: {operation}"));
        }
    }
    lines.push(format!(
        "Coding agents: {}",
        if status.agents_enabled {
            "allowed"
        } else {
            "off (Settings → Command Line)"
        }
    ));
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_keep_their_method_and_params_on_the_wire() {
        let request = Request {
            v: PROTOCOL_VERSION,
            token: "secret".into(),
            caller: Caller::Agent {
                name: "codex".into(),
            },
            call: Call::Commit {
                repo: PathBuf::from("/work/ryft"),
                message: "Fix it".into(),
                profile: None,
            },
        };
        let value = serde_json::to_value(&request).unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "v": 1,
                "token": "secret",
                "caller": { "kind": "agent", "name": "codex" },
                "method": "commit",
                "params": { "repo": "/work/ryft", "message": "Fix it" }
            })
        );
        assert_eq!(serde_json::from_value::<Request>(value).unwrap(), request);
        let profiles: Request = serde_json::from_str(
            r#"{"v":1,"token":"t","caller":{"kind":"terminal"},"method":"profiles"}"#,
        )
        .unwrap();
        assert_eq!(profiles.call, Call::Profiles);
    }

    #[test]
    fn options_pick_the_message_and_reject_mistakes() {
        let arguments = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let Ok(Parsed::Command(options)) = parse(
            &arguments(&[
                "-m", "Subject", "-m", "Body", "--repo", "/", "--agent", "amp",
            ]),
            "commit",
        ) else {
            panic!("commit should parse");
        };
        assert_eq!(
            options.call,
            Call::Commit {
                repo: std::fs::canonicalize("/").unwrap(),
                message: "Subject\n\nBody".into(),
                profile: None,
            }
        );
        assert_eq!(options.caller, Caller::Agent { name: "amp".into() });
        assert!(parse(&arguments(&[]), "commit").is_err());
        assert!(parse(&arguments(&["-m", "x", "-F", "f"]), "commit").is_err());
        assert!(parse(&arguments(&["--force-with-lease"]), "commit").is_err());
        assert!(parse(&arguments(&["extra"]), "push").is_err());
        // Anything but a command name still opens as a path.
        assert!(run(&arguments(&["ryft", "./commit"])).is_none());
        assert!(run(&arguments(&["ryft"])).is_none());
    }

    #[test]
    fn the_server_answers_only_requests_with_its_token() {
        let config = tempfile::tempdir().unwrap();
        let (server, requests) = CliServer::start(config.path()).unwrap();
        let path = endpoint_path(config.path());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        assert_eq!(read_endpoint(&path).as_ref(), Some(server.endpoint()));
        let answer = std::thread::spawn(move || {
            let incoming = requests.recv_blocking().unwrap();
            assert_eq!(incoming.call, Call::Profiles);
            incoming
                .reply
                .send_blocking(Response::success(ProfilesResult { profiles: vec![] }))
                .unwrap();
        });

        let exchange = |token: &str| {
            let mut stream = TcpStream::connect(server.endpoint().addr).unwrap();
            let request = format!(
                "{{\"v\":1,\"token\":\"{token}\",\"caller\":{{\"kind\":\"terminal\"}},\"method\":\"profiles\"}}\n"
            );
            stream.write_all(request.as_bytes()).unwrap();
            let mut line = String::new();
            BufReader::new(stream).read_line(&mut line).unwrap();
            line
        };
        assert_eq!(exchange("wrong"), "");
        let line = exchange(&server.endpoint().token.clone());
        let response: Response = serde_json::from_str(line.trim()).unwrap();
        assert!(response.ok);
        answer.join().unwrap();

        server.remove_endpoint();
        assert!(!path.exists());
    }
}
