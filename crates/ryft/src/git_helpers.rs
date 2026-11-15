use std::{
    collections::HashMap,
    io::{self, BufRead as _, BufReader, Write as _},
    net::{SocketAddr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::ExitCode,
    sync::{Arc, Mutex, MutexGuard, mpsc},
    time::Duration,
};

use ryft_git::HelperCommands;
use serde::{Deserialize, Serialize};

use crate::profile::shell_quote;

const PROMPT_TIMEOUT: Duration = Duration::from_secs(10 * 60);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionContext {
    pub profile_id: String,
    pub profile_name: String,
    pub remote_url: Option<String>,
    pub accounts: Vec<(String, String)>,
    pub tokens: Vec<(String, String, String)>,
    pub interactive: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PromptKind {
    Username { url: String },
    Password { username: String, host: String },
    Passphrase,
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
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingToken {
    pub profile_id: String,
    pub host: String,
    pub username: String,
    pub token: String,
}

struct Session {
    context: SessionContext,
    pending_tokens: Vec<PendingToken>,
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
                    let sessions = accept_sessions.clone();
                    let sender = sender.clone();
                    let spawned = std::thread::Builder::new()
                        .name("ryft-askpass-connection".into())
                        .spawn(move || {
                            if let Err(error) = serve_connection(stream, &sessions, &sender) {
                                tracing::warn!("askpass connection failed: {error}");
                            }
                        });
                    if let Err(error) = spawned {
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
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    reader.read_line(&mut line)?;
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
    if let Some(answer) = auto_answer(&request.prompt, &context) {
        return Some(answer);
    }
    if !context.interactive {
        return None;
    }
    let kind = classify_prompt(&request.prompt);
    let (reply_sender, reply_receiver) = mpsc::sync_channel(1);
    let visible = SessionContext {
        tokens: Vec::new(),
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
    if let (Some(answer), true, PromptKind::Password { username, host }) =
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
    reply.answer
}

fn url_host(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority = rest.split('/').next().unwrap_or(rest);
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    host.split(':').next().unwrap_or(host)
}

pub fn classify_prompt(prompt: &str) -> PromptKind {
    let trimmed = prompt.trim_end();
    let quoted = |prefix: &str| -> Option<String> {
        let rest = trimmed.strip_prefix(prefix)?;
        let (inside, tail) = rest.split_once('\'')?;
        let tail = tail.trim();
        (tail == ":" || tail.is_empty()).then(|| inside.to_string())
    };
    if let Some(url) = quoted("Username for '") {
        return PromptKind::Username { url };
    }
    if let Some(url) = quoted("Password for '")
        && let Some((scheme, rest)) = url.split_once("://")
        && (scheme == "https" || scheme == "http")
        && let Some((username, host)) = rest.split_once('@')
        && !username.is_empty()
        && !host.is_empty()
    {
        return PromptKind::Password {
            username: username.to_string(),
            host: host.trim_end_matches('/').to_string(),
        };
    }
    let lower = trimmed.to_lowercase();
    if lower.contains("passphrase") {
        PromptKind::Passphrase
    } else if lower.contains("(yes/no") {
        PromptKind::HostKeyConfirm
    } else {
        PromptKind::Other
    }
}

pub fn auto_answer(prompt: &str, session: &SessionContext) -> Option<String> {
    match classify_prompt(prompt) {
        PromptKind::Username { url } => {
            let host = url_host(&url);
            session
                .accounts
                .iter()
                .find(|(account_host, _)| account_host == host)
                .map(|(_, username)| username.clone())
        }
        PromptKind::Password { username, host } => {
            let host = url_host(&host);
            session
                .tokens
                .iter()
                .find(|(token_host, token_username, _)| {
                    token_host == host && *token_username == username
                })
                .map(|(_, _, token)| token.clone())
        }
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

/// `GIT_SEQUENCE_EDITOR` mode: replaces git's todo list with Ryft's plan.
pub fn run_sequence_editor(todo_path: &Path) -> ExitCode {
    let result = std::env::var_os("RYFT_REBASE_TODO")
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "RYFT_REBASE_TODO is not set"))
        .and_then(|plan| std::fs::copy(plan, todo_path).map(|_| ()));
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("ryft sequence editor: {error}");
            ExitCode::FAILURE
        }
    }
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
            remote_url: Some("https://github.com/acme/app.git".into()),
            accounts: vec![("github.com".into(), "ada".into())],
            tokens: vec![("github.com".into(), "ada".into(), "secret-token".into())],
            interactive: true,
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
                host: "github.com".into()
            }
        );
        assert_eq!(
            classify_prompt("Enter passphrase for key '/Users/ada/.ssh/id_ed25519': "),
            PromptKind::Passphrase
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
}
