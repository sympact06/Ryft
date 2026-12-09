use std::{
    collections::HashMap,
    io::{self, BufRead as _, BufReader, Read as _, Write as _},
    net::{SocketAddr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::ExitCode,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    time::Duration,
};

use ryft_git::HelperCommands;
use serde::{Deserialize, Serialize};

use crate::profile::shell_quote;

const PROMPT_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// How long a connection may take to send its request.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// A prompt is one line of text; anything longer isn't from git.
const MAX_REQUEST_BYTES: u64 = 64 * 1024;
/// Connections served at once; each may wait on a dialog.
const MAX_CONNECTIONS: usize = 16;
/// How often Git LFS may ask for a token the server hasn't confirmed before
/// the operation stops answering for that host. Git asks once per process,
/// but Git LFS asks again after every rejection, forever.
const MAX_LFS_TOKEN_REQUESTS: usize = 20;

/// What an askpass session may answer. It holds only the secrets the
/// operation needs, because every process git starts (hooks, filters,
/// credential helpers) can ask the session too.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionContext {
    pub profile_id: String,
    pub profile_name: String,
    /// `(origin, username)` of the profile's HTTPS accounts, such as
    /// `("https://github.com", "ada")`.
    pub accounts: Vec<(String, String)>,
    /// `(origin, username, token)` for the servers the operation contacts.
    pub tokens: Vec<(String, String, String)>,
    /// `(private key path, passphrase)` remembered in the keychain.
    pub passphrases: Vec<(String, String)>,
    /// Private key paths whose passphrase the user may ask Ryft to remember.
    pub rememberable_keys: Vec<String>,
    pub interactive: bool,
    /// The GitHub API that checks the github.com token when an operation
    /// asks for it again.
    pub github_api: Option<ryft_github::Endpoints>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PromptKind {
    Username {
        url: String,
    },
    Password {
        username: String,
        host: String,
        /// `scheme://host[:port]` of the URL git asks about.
        origin: String,
    },
    /// `key` is the key file the prompt names, when it names one.
    Passphrase {
        key: Option<String>,
    },
    HostKeyConfirm,
    Other,
}

pub struct PromptRequest {
    pub prompt: String,
    pub kind: PromptKind,
    pub session: SessionContext,
    pub reply: mpsc::SyncSender<PromptReply>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PromptReply {
    pub answer: Option<String>,
    pub save_token: bool,
    pub remember_passphrase: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingToken {
    pub profile_id: String,
    pub host: String,
    pub username: String,
    pub token: String,
}

/// A passphrase the user asked Ryft to remember, saved once the operation
/// succeeds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingPassphrase {
    pub profile_id: String,
    pub key_path: String,
    pub passphrase: String,
}

struct Session {
    context: SessionContext,
    pending_tokens: Vec<PendingToken>,
    pending_passphrases: Vec<PendingPassphrase>,
    /// Keys answered with a remembered passphrase. A second prompt for one
    /// of them means the remembered passphrase was wrong.
    answered_saved: Vec<String>,
    /// How often each origin's saved token was asked for, and how often of
    /// that by Git LFS.
    tokens_given: HashMap<String, (usize, usize)>,
    /// Whether the server accepted each origin's saved token, once checked:
    /// `None` when it couldn't tell, such as for hosts other than github.com.
    tokens_checked: HashMap<String, Option<bool>>,
}

type Sessions = Arc<Mutex<HashMap<String, Session>>>;

fn lock(sessions: &Sessions) -> MutexGuard<'_, HashMap<String, Session>> {
    sessions
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[derive(Serialize, Deserialize)]
struct AskpassRequest {
    session: String,
    prompt: String,
}

#[derive(Serialize, Deserialize)]
struct AskpassResponse {
    answer: Option<String>,
}

/// Answers `GIT_ASKPASS`/`SSH_ASKPASS` prompts from git child processes. Each
/// running operation registers a session; the Ryft binary, launched by git in
/// askpass mode, forwards the prompt here over loopback TCP.
#[derive(Clone)]
pub struct AskpassServer {
    address: SocketAddr,
    program: PathBuf,
    sessions: Sessions,
}

pub struct AskpassSessionHandle {
    id: String,
    sessions: Sessions,
}

impl AskpassSessionHandle {
    pub fn take_pending_tokens(&self) -> Vec<PendingToken> {
        lock(&self.sessions)
            .get_mut(&self.id)
            .map(|session| std::mem::take(&mut session.pending_tokens))
            .unwrap_or_default()
    }

    pub fn take_pending_passphrases(&self) -> Vec<PendingPassphrase> {
        lock(&self.sessions)
            .get_mut(&self.id)
            .map(|session| std::mem::take(&mut session.pending_passphrases))
            .unwrap_or_default()
    }

    /// The keys answered with a remembered passphrase so far.
    pub fn take_answered_saved_passphrases(&self) -> Vec<String> {
        lock(&self.sessions)
            .get_mut(&self.id)
            .map(|session| std::mem::take(&mut session.answered_saved))
            .unwrap_or_default()
    }
}

impl Drop for AskpassSessionHandle {
    fn drop(&mut self) {
        lock(&self.sessions).remove(&self.id);
    }
}

impl AskpassServer {
    /// `program` is the executable git runs as its askpass helper: Ryft
    /// itself, or the built `ryft` binary in tests.
    pub fn start(
        program: PathBuf,
    ) -> io::Result<(AskpassServer, smol::channel::Receiver<PromptRequest>)> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let address = listener.local_addr()?;
        let sessions: Sessions = Arc::default();
        let (sender, receiver) = smol::channel::unbounded();
        let accept_sessions = sessions.clone();
        let connections = Arc::new(AtomicUsize::new(0));
        std::thread::Builder::new()
            .name("ryft-askpass".into())
            .spawn(move || {
                for stream in listener.incoming() {
                    let stream = match stream {
                        Ok(stream) => stream,
                        Err(error) => {
                            tracing::warn!("askpass accept failed: {error}");
                            continue;
                        }
                    };
                    if connections.fetch_add(1, Ordering::SeqCst) >= MAX_CONNECTIONS {
                        connections.fetch_sub(1, Ordering::SeqCst);
                        tracing::warn!("askpass refused a connection: too many at once");
                        continue;
                    }
                    let sessions = accept_sessions.clone();
                    let sender = sender.clone();
                    let connection_count = connections.clone();
                    let spawned = std::thread::Builder::new()
                        .name("ryft-askpass-connection".into())
                        .spawn(move || {
                            if let Err(error) = serve_connection(stream, &sessions, &sender) {
                                tracing::warn!("askpass connection failed: {error}");
                            }
                            connection_count.fetch_sub(1, Ordering::SeqCst);
                        });
                    if let Err(error) = spawned {
                        connections.fetch_sub(1, Ordering::SeqCst);
                        tracing::warn!("couldn't start askpass connection thread: {error}");
                    }
                }
            })?;
        Ok((
            AskpassServer {
                address,
                program,
                sessions,
            },
            receiver,
        ))
    }

    pub fn register(&self, context: SessionContext) -> AskpassSessionHandle {
        let id = uuid::Uuid::new_v4().simple().to_string();
        lock(&self.sessions).insert(
            id.clone(),
            Session {
                context,
                pending_tokens: Vec::new(),
                pending_passphrases: Vec::new(),
                answered_saved: Vec::new(),
                tokens_given: HashMap::new(),
                tokens_checked: HashMap::new(),
            },
        );
        AskpassSessionHandle {
            id,
            sessions: self.sessions.clone(),
        }
    }

    pub fn env(&self, handle: &AskpassSessionHandle) -> Vec<(String, String)> {
        let program = self.program.display().to_string();
        vec![
            ("GIT_ASKPASS".into(), program.clone()),
            ("SSH_ASKPASS".into(), program),
            ("SSH_ASKPASS_REQUIRE".into(), "force".into()),
            ("RYFT_ASKPASS_ADDR".into(), self.address.to_string()),
            ("RYFT_ASKPASS_SESSION".into(), handle.id.clone()),
        ]
    }
}

fn serve_connection(
    stream: TcpStream,
    sessions: &Sessions,
    sender: &smol::channel::Sender<PromptRequest>,
) -> io::Result<()> {
    stream.set_read_timeout(Some(REQUEST_TIMEOUT))?;
    stream.set_write_timeout(Some(REQUEST_TIMEOUT))?;
    let mut reader = BufReader::new(stream.try_clone()?.take(MAX_REQUEST_BYTES));
    let mut line = String::new();
    reader.read_line(&mut line)?;
    if !line.ends_with('\n') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "askpass request too long or incomplete",
        ));
    }
    let request: AskpassRequest = serde_json::from_str(line.trim())
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let answer = answer_prompt(&request, sessions, sender);
    let mut stream = stream;
    let response = serde_json::to_string(&AskpassResponse { answer })
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    stream.write_all(response.as_bytes())?;
    stream.write_all(b"\n")?;
    stream.flush()
}

fn answer_prompt(
    request: &AskpassRequest,
    sessions: &Sessions,
    sender: &smol::channel::Sender<PromptRequest>,
) -> Option<String> {
    let context = lock(sessions).get(&request.session)?.context.clone();
    let kind = classify_prompt(&request.prompt);
    if let PromptKind::Passphrase { key } = &kind
        && let Some(passphrase) = remembered_passphrase(&request.session, key.as_deref(), sessions)
    {
        return Some(passphrase);
    }
    if let Some(answer) = auto_answer(&request.prompt, &context) {
        return match &kind {
            PromptKind::Password { origin, .. } => {
                let from_lfs = request.prompt.starts_with("Password for \"");
                saved_token(
                    &request.session,
                    origin,
                    from_lfs,
                    answer,
                    &context,
                    sessions,
                )
            }
            _ => Some(answer),
        };
    }
    // github.com logins come from the profile's GitHub sign-in only: without
    // one git fails, and the failure offers to sign in to GitHub.
    if !context.interactive || is_github_login(&kind) {
        return None;
    }
    let (reply_sender, reply_receiver) = mpsc::sync_channel(1);
    let visible = SessionContext {
        tokens: Vec::new(),
        passphrases: Vec::new(),
        ..context.clone()
    };
    sender
        .send_blocking(PromptRequest {
            prompt: request.prompt.clone(),
            kind: kind.clone(),
            session: visible,
            reply: reply_sender,
        })
        .ok()?;
    let reply = reply_receiver.recv_timeout(PROMPT_TIMEOUT).ok()?;
    if let (Some(answer), true, PromptKind::Password { username, host, .. }) =
        (&reply.answer, reply.save_token, &kind)
        && let Some(session) = lock(sessions).get_mut(&request.session)
    {
        session.pending_tokens.push(PendingToken {
            profile_id: context.profile_id.clone(),
            host: host.clone(),
            username: username.clone(),
            token: answer.clone(),
        });
    }
    if let (Some(answer), true, PromptKind::Passphrase { key }) =
        (&reply.answer, reply.remember_passphrase, &kind)
        && let Some(key_path) = matching_key(
            key.as_deref(),
            context.rememberable_keys.iter().map(String::as_str),
        )
        && let Some(session) = lock(sessions).get_mut(&request.session)
    {
        // A retyped passphrase replaces the one entered before it.
        session
            .pending_passphrases
            .retain(|pending| pending.key_path != key_path);
        session.pending_passphrases.push(PendingPassphrase {
            profile_id: context.profile_id.clone(),
            key_path: key_path.to_string(),
            passphrase: answer.clone(),
        });
    }
    reply.answer
}

/// The saved token for `origin`, unless the server rejected it or Git LFS
/// keeps asking: LFS asks again after every rejection, so a rejected token
/// would retry forever. A repeated github.com request checks the token with
/// GitHub once, and a token GitHub accepts answers every later request, such
/// as one per submodule. For a token nobody confirmed, more than
/// `MAX_LFS_TOKEN_REQUESTS` requests from LFS refuse the host for the rest of
/// the operation, including git's own requests, which LFS falls back to.
fn saved_token(
    session_id: &str,
    origin: &str,
    from_lfs: bool,
    token: String,
    context: &SessionContext,
    sessions: &Sessions,
) -> Option<String> {
    let ((given, lfs_requests), checked) = {
        let mut sessions = lock(sessions);
        let session = sessions.get_mut(session_id)?;
        let counts = session.tokens_given.entry(origin.to_string()).or_default();
        counts.0 += 1;
        counts.1 += usize::from(from_lfs);
        (*counts, session.tokens_checked.get(origin).copied())
    };
    if given == 1 {
        return Some(token);
    }
    let accepted = match (checked, &context.github_api) {
        (Some(accepted), _) => accepted,
        (None, Some(api)) if Some(origin) == account_origin(crate::github::HOST).as_deref() => {
            // Only a definite answer counts: a network error leaves the cap.
            let accepted =
                match ryft_github::GitHubClient::new(api.clone(), token.clone()).current_user() {
                    Ok(_) => Some(true),
                    Err(ryft_github::GitHubError::Unauthorized) => Some(false),
                    Err(_) => None,
                };
            if let Some(session) = lock(sessions).get_mut(session_id) {
                session.tokens_checked.insert(origin.to_string(), accepted);
            }
            accepted
        }
        (None, _) => None,
    };
    match accepted {
        Some(accepted) => accepted.then_some(token),
        None => (lfs_requests <= MAX_LFS_TOKEN_REQUESTS).then_some(token),
    }
}

/// The remembered passphrase of the key a prompt asks for. A key that asks
/// again after its remembered passphrase was given gets the dialog instead,
/// so the user can type the right one.
fn remembered_passphrase(
    session_id: &str,
    key: Option<&str>,
    sessions: &Sessions,
) -> Option<String> {
    let mut sessions = lock(sessions);
    let session = sessions.get_mut(session_id)?;
    let (path, passphrase) = {
        let path = matching_key(
            key,
            session
                .context
                .passphrases
                .iter()
                .map(|(path, _)| path.as_str()),
        )?;
        session
            .context
            .passphrases
            .iter()
            .find(|(candidate, _)| candidate == path)?
            .clone()
    };
    let answered = session.answered_saved.contains(&path);
    if answered && key.is_some() {
        return None;
    }
    if !answered {
        session.answered_saved.push(path);
    }
    Some(passphrase)
}

/// The candidate key a passphrase prompt is for: the same file, comparing
/// paths the way git's msys ssh and Windows spell them alike, or, when the
/// prompt names no key, the only candidate.
pub fn matching_key<'a>(
    prompt_key: Option<&str>,
    candidates: impl IntoIterator<Item = &'a str>,
) -> Option<&'a str> {
    let mut candidates = candidates.into_iter();
    match prompt_key {
        Some(key) => {
            let key = normalized_key_path(key);
            candidates.find(|candidate| normalized_key_path(candidate) == key)
        }
        None => {
            let only = candidates.next()?;
            candidates.next().is_none().then_some(only)
        }
    }
}

/// `path` with `/` separators and msys' `/c/…` spelled `c:/…`; on Windows,
/// where paths ignore case, also lowercased.
fn normalized_key_path(path: &str) -> String {
    let path = path.trim().replace('\\', "/");
    let bytes = path.as_bytes();
    let path = match bytes {
        [b'/', drive, b'/', ..] if drive.is_ascii_alphabetic() => {
            format!("{}:/{}", *drive as char, &path[3..])
        }
        _ => path,
    };
    if cfg!(windows) || path.as_bytes().get(1) == Some(&b':') {
        path.to_lowercase()
    } else {
        path
    }
}

/// The key file a passphrase prompt names: ssh's `Enter passphrase for key
/// '<path>':` or ssh-keygen's `Enter passphrase for "<path>"`.
fn prompt_key_path(prompt: &str) -> Option<String> {
    let prompt = prompt.trim();
    let (rest, quote) = if let Some(rest) = prompt.strip_prefix("Enter passphrase for key '") {
        (rest, '\'')
    } else {
        (prompt.strip_prefix("Enter passphrase for \"")?, '"')
    };
    let (path, _) = rest.rsplit_once(quote)?;
    (!path.is_empty()).then(|| path.to_string())
}

/// `scheme://host[:port]` of a URL, lowercased and without the scheme's
/// default port, so a secret for `https://github.com` never answers for
/// `http://github.com` or another port. `None` for URLs without a scheme,
/// such as scp-style SSH remotes.
pub fn url_origin(url: &str) -> Option<String> {
    let (scheme, rest) = url.trim().split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    let host_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    if scheme.is_empty() || host_port.is_empty() {
        return None;
    }
    let scheme = scheme.to_lowercase();
    let host_port = host_port.to_lowercase();
    let default_port = match scheme.as_str() {
        "https" => Some(":443"),
        "http" => Some(":80"),
        "ssh" => Some(":22"),
        _ => None,
    };
    let host_port = default_port
        .and_then(|port| host_port.strip_suffix(port))
        .unwrap_or(&host_port);
    Some(format!("{scheme}://{host_port}"))
}

/// The origin of an HTTPS account's `host` (which may include a port).
pub fn account_origin(host: &str) -> Option<String> {
    url_origin(&format!("https://{}", host.trim()))
}

pub fn classify_prompt(prompt: &str) -> PromptKind {
    let trimmed = prompt.trim_end();
    // Git asks `Username for 'https://host': `; Git LFS, which runs the
    // askpass helper itself, asks `Username for "https://host"`.
    let quoted = |what: &str| -> Option<String> {
        let rest = trimmed.strip_prefix(what)?.strip_prefix(" for ")?;
        let quote = rest
            .chars()
            .next()
            .filter(|quote| matches!(quote, '\'' | '"'))?;
        let (inside, tail) = rest[1..].split_once(quote)?;
        let tail = tail.trim();
        (tail == ":" || tail.is_empty()).then(|| inside.to_string())
    };
    if let Some(url) = quoted("Username") {
        return PromptKind::Username { url };
    }
    if let Some(url) = quoted("Password")
        && let Some((scheme, rest)) = url.split_once("://")
        && (scheme == "https" || scheme == "http")
        && let Some((username, host)) = rest.split_once('@')
        && !username.is_empty()
        && !host.is_empty()
        && let Some(origin) = url_origin(&url)
    {
        return PromptKind::Password {
            username: username.to_string(),
            host: host.trim_end_matches('/').to_string(),
            origin,
        };
    }
    let lower = trimmed.to_lowercase();
    if lower.contains("passphrase") {
        PromptKind::Passphrase {
            key: prompt_key_path(trimmed),
        }
    } else if lower.contains("(yes/no") {
        PromptKind::HostKeyConfirm
    } else {
        PromptKind::Other
    }
}

fn is_github_login(kind: &PromptKind) -> bool {
    let origin = match kind {
        PromptKind::Username { url } => url_origin(url),
        PromptKind::Password { origin, .. } => Some(origin.clone()),
        _ => None,
    };
    origin == account_origin(crate::github::HOST)
}

/// Answers from the session's accounts and tokens, only for the exact origin
/// the prompt names.
pub fn auto_answer(prompt: &str, session: &SessionContext) -> Option<String> {
    match classify_prompt(prompt) {
        PromptKind::Username { url } => {
            let origin = url_origin(&url)?;
            session
                .accounts
                .iter()
                .find(|(account_origin, _)| *account_origin == origin)
                .map(|(_, username)| username.clone())
        }
        PromptKind::Password {
            username, origin, ..
        } => session
            .tokens
            .iter()
            .find(|(token_origin, token_username, _)| {
                *token_origin == origin && *token_username == username
            })
            .map(|(_, _, token)| token.clone()),
        _ => None,
    }
}

pub fn run_askpass_client(prompt: String) -> ExitCode {
    match ask(&prompt) {
        Ok(Some(answer)) => {
            println!("{answer}");
            ExitCode::SUCCESS
        }
        Ok(None) => ExitCode::FAILURE,
        Err(error) => {
            eprintln!("ryft askpass: {error}");
            ExitCode::FAILURE
        }
    }
}

fn ask(prompt: &str) -> io::Result<Option<String>> {
    let address = std::env::var("RYFT_ASKPASS_ADDR")
        .map_err(|_| io::Error::new(io::ErrorKind::NotFound, "RYFT_ASKPASS_ADDR is not set"))?;
    let session = std::env::var("RYFT_ASKPASS_SESSION").unwrap_or_default();
    let mut stream = TcpStream::connect(address)?;
    let request = serde_json::to_string(&AskpassRequest {
        session,
        prompt: prompt.to_string(),
    })
    .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    stream.write_all(request.as_bytes())?;
    stream.write_all(b"\n")?;
    stream.flush()?;
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line)?;
    let response: AskpassResponse = serde_json::from_str(line.trim())
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    Ok(response.answer)
}

/// The shell commands git runs as `GIT_SEQUENCE_EDITOR` and `GIT_EDITOR`
/// during an interactive rebase: `program` in editor-helper mode.
pub fn helper_commands(program: &Path) -> HelperCommands {
    let program = shell_quote(&program.display().to_string());
    HelperCommands {
        sequence_editor: format!("{program} --ryft-sequence-editor"),
        message_editor: format!("{program} --ryft-message-editor"),
    }
}

/// `GIT_SEQUENCE_EDITOR` mode: replaces git's todo list with Ryft's plan when
/// the plan covers exactly the commits git listed. Otherwise it exits
/// non-zero, so git aborts the rebase without changing anything.
pub fn run_sequence_editor(todo_path: &Path) -> ExitCode {
    match apply_rebase_plan(todo_path) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            // Git reports the editor's first line as the failure summary.
            eprintln!("error: {error}");
            ExitCode::FAILURE
        }
    }
}

fn apply_rebase_plan(todo_path: &Path) -> io::Result<()> {
    let plan_path = std::env::var_os("RYFT_REBASE_TODO")
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "RYFT_REBASE_TODO is not set"))?;
    let plan = std::fs::read_to_string(plan_path)?;
    let todo = std::fs::read_to_string(todo_path)?;
    if let Some(problem) = plan_mismatch(&todo, &plan) {
        return Err(io::Error::other(problem));
    }
    std::fs::write(todo_path, plan)
}

/// Why Ryft's rebase `plan` doesn't fit git's `todo` list, or `None` when
/// every commit git listed is in the plan, kept or dropped, and the plan names
/// no other commit.
fn plan_mismatch(todo: &str, plan: &str) -> Option<String> {
    let listed = todo_commits(todo);
    let planned = todo_commits(plan);
    let short = |oid: &str| oid.chars().take(7).collect::<String>();
    if let Some(missing) = listed
        .iter()
        .find(|oid| !planned.iter().any(|entry| same_commit(entry, oid)))
    {
        return Some(format!(
            "The branch has commit {} that the rebase plan doesn't include, so Ryft stopped the rebase. Plan it again.",
            short(missing)
        ));
    }
    planned
        .iter()
        .find(|entry| !listed.iter().any(|oid| same_commit(entry, oid)))
        .map(|extra| {
            format!(
                "Commit {} of the rebase plan isn't on the branch anymore, so Ryft stopped the rebase. Plan it again.",
                short(extra)
            )
        })
}

/// The commit names of a rebase todo list's commit lines, in order.
fn todo_commits(todo: &str) -> Vec<&str> {
    todo.lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            let command = words.next()?;
            let names_commit = matches!(
                command,
                "pick"
                    | "p"
                    | "reword"
                    | "r"
                    | "edit"
                    | "e"
                    | "squash"
                    | "s"
                    | "fixup"
                    | "f"
                    | "drop"
                    | "d"
            );
            // `fixup -C <commit>` puts its option before the commit.
            names_commit
                .then(|| words.find(|word| !word.starts_with('-')))
                .flatten()
        })
        .collect()
}

/// Whether two object names name the same commit; git abbreviates them in
/// its todo list, so one may be a prefix of the other.
fn same_commit(a: &str, b: &str) -> bool {
    let (a, b) = (a.to_ascii_lowercase(), b.to_ascii_lowercase());
    a.len().min(b.len()) >= 4 && (a.starts_with(&b) || b.starts_with(&a))
}

/// `GIT_EDITOR` mode during an interactive rebase: supplies the new message
/// for the commit being reworded and leaves every other message unchanged.
pub fn run_message_editor(message_path: &Path) -> ExitCode {
    match reword_message(message_path) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("ryft message editor: {error}");
            ExitCode::FAILURE
        }
    }
}

fn reword_message(message_path: &Path) -> io::Result<()> {
    let Some(git_dir) = message_path.parent() else {
        return Ok(());
    };
    let Some(reword_directory) = std::env::var_os("RYFT_REWORD_DIR").map(PathBuf::from) else {
        return Ok(());
    };
    let done = match std::fs::read_to_string(git_dir.join("rebase-merge").join("done")) {
        Ok(done) => done,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let Some(last) = done.lines().rev().find(|line| !line.trim().is_empty()) else {
        return Ok(());
    };
    let mut words = last.split_whitespace();
    let (Some(action), Some(oid)) = (words.next(), words.next()) else {
        return Ok(());
    };
    if action != "reword" && action != "r" {
        return Ok(());
    }
    let entries = match std::fs::read_dir(&reword_directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(oid) && name.ends_with(".txt") {
            std::fs::copy(entry.path(), message_path)?;
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session() -> SessionContext {
        SessionContext {
            profile_id: "work".into(),
            profile_name: "Work".into(),
            accounts: vec![("https://github.com".into(), "ada".into())],
            tokens: vec![(
                "https://github.com".into(),
                "ada".into(),
                "secret-token".into(),
            )],
            interactive: true,
            ..SessionContext::default()
        }
    }

    #[test]
    fn classifies_real_prompts() {
        assert_eq!(
            classify_prompt("Username for 'https://github.com': "),
            PromptKind::Username {
                url: "https://github.com".into()
            }
        );
        assert_eq!(
            classify_prompt("Password for 'https://ada@github.com': "),
            PromptKind::Password {
                username: "ada".into(),
                host: "github.com".into(),
                origin: "https://github.com".into(),
            }
        );
        // Git LFS's own wording, from `fmt.Sprintf("%s for %q", …)`.
        assert_eq!(
            classify_prompt("Username for \"https://github.com\""),
            PromptKind::Username {
                url: "https://github.com".into()
            }
        );
        assert_eq!(
            classify_prompt("Password for \"https://ada@github.com\""),
            PromptKind::Password {
                username: "ada".into(),
                host: "github.com".into(),
                origin: "https://github.com".into(),
            }
        );
        assert_eq!(
            classify_prompt("Password for \"https://ada@github.com'"),
            PromptKind::Other
        );
        assert_eq!(
            classify_prompt("Enter passphrase for key '/Users/ada/.ssh/id_ed25519': "),
            PromptKind::Passphrase {
                key: Some("/Users/ada/.ssh/id_ed25519".into())
            }
        );
        assert_eq!(
            classify_prompt(
                "Enter passphrase for \"/Users/ada/.ssh/signing\" (empty for no passphrase): "
            ),
            PromptKind::Passphrase {
                key: Some("/Users/ada/.ssh/signing".into())
            }
        );
        assert_eq!(
            classify_prompt("Enter passphrase for \"C:\\Users\\ada\\.ssh\\signing\": "),
            PromptKind::Passphrase {
                key: Some("C:\\Users\\ada\\.ssh\\signing".into())
            }
        );
        assert_eq!(
            classify_prompt("Enter same passphrase again: "),
            PromptKind::Passphrase { key: None }
        );
        let host_key = "The authenticity of host 'github.com (140.82.121.4)' can't be established.\nED25519 key fingerprint is SHA256:+DiY3wvvV6TuJJhbpZisF/zLDA0zPMSvHdkr4UvCOqU.\nThis key is not known by any other names.\nAre you sure you want to continue connecting (yes/no/[fingerprint])? ";
        assert_eq!(classify_prompt(host_key), PromptKind::HostKeyConfirm);
        assert_eq!(
            classify_prompt("Password for 'https://github.com': "),
            PromptKind::Other
        );
        assert_eq!(classify_prompt("Something else"), PromptKind::Other);
    }

    #[test]
    fn answers_from_profile_accounts() {
        let session = session();
        assert_eq!(
            auto_answer("Username for 'https://github.com': ", &session).as_deref(),
            Some("ada")
        );
        assert_eq!(
            auto_answer("Password for 'https://ada@github.com': ", &session).as_deref(),
            Some("secret-token")
        );
        assert_eq!(
            auto_answer("Password for 'https://bob@github.com': ", &session),
            None
        );
        assert_eq!(
            auto_answer("Username for 'https://gitlab.com': ", &session),
            None
        );
        assert_eq!(
            auto_answer("Enter passphrase for key 'x': ", &session),
            None
        );
    }

    #[test]
    fn tokens_answer_only_their_exact_origin() {
        let session = session();
        for prompt in [
            "Password for 'http://ada@github.com': ",
            "Password for 'https://ada@github.com:8443': ",
            "Password for 'https://ada@github.com.evil.example': ",
        ] {
            assert_eq!(auto_answer(prompt, &session), None, "{prompt}");
        }
        assert_eq!(
            auto_answer("Password for 'https://ada@GitHub.com:443/': ", &session).as_deref(),
            Some("secret-token")
        );
        assert_eq!(
            auto_answer("Username for 'http://github.com': ", &session),
            None
        );
    }

    #[test]
    fn url_origins_keep_scheme_and_port() {
        assert_eq!(
            url_origin("https://ada@GitHub.com:443/acme/app.git").as_deref(),
            Some("https://github.com")
        );
        assert_eq!(
            url_origin("https://git.example.com:8443/app.git").as_deref(),
            Some("https://git.example.com:8443")
        );
        assert_eq!(
            url_origin("http://github.com/acme/app").as_deref(),
            Some("http://github.com")
        );
        assert_eq!(url_origin("git@github.com:acme/app.git"), None);
        assert_eq!(
            account_origin("git.example.com:8443").as_deref(),
            Some("https://git.example.com:8443")
        );
    }

    #[test]
    fn passphrase_prompts_match_the_exact_key() {
        let keys = [
            "C:\\Users\\ada\\.ssh\\id_ed25519",
            "/Users/ada/.ssh/signing",
        ];
        assert_eq!(
            matching_key(Some("/c/Users/ada/.ssh/id_ed25519"), keys),
            Some("C:\\Users\\ada\\.ssh\\id_ed25519")
        );
        assert_eq!(
            matching_key(Some("/Users/ada/.ssh/signing"), keys),
            Some("/Users/ada/.ssh/signing")
        );
        assert_eq!(matching_key(Some("/tmp/signing"), keys), None);
        assert_eq!(matching_key(None, keys), None);
        assert_eq!(
            matching_key(None, ["/Users/ada/.ssh/signing"]),
            Some("/Users/ada/.ssh/signing")
        );
        assert_eq!(matching_key(None, []), None);
    }
}
