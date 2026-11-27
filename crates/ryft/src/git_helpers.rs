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
    /// `(private key path, passphrase)` remembered in the keychain.
    pub passphrases: Vec<(String, String)>,
    /// Private key paths whose passphrase the user may ask Ryft to remember.
    pub rememberable_keys: Vec<String>,
    pub interactive: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PromptKind {
    Username {
        url: String,
    },
    Password {
        username: String,
        host: String,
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
                pending_passphrases: Vec::new(),
                answered_saved: Vec::new(),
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
    let kind = classify_prompt(&request.prompt);
    if let PromptKind::Passphrase { key } = &kind
        && let Some(passphrase) = remembered_passphrase(&request.session, key.as_deref(), sessions)
    {
        return Some(passphrase);
    }
    if let Some(answer) = auto_answer(&request.prompt, &context) {
        return Some(answer);
    }
    if !context.interactive {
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

/// The candidate key a passphrase prompt is for: the one with the same file
/// name (git's msys ssh and Windows spell the same path differently), or,
/// when the prompt names no key, the only candidate.
pub fn matching_key<'a>(
    prompt_key: Option<&str>,
    candidates: impl IntoIterator<Item = &'a str>,
) -> Option<&'a str> {
    let file_name = |path: &str| -> Option<String> {
        path.trim()
            .rsplit(['/', '\\'])
            .next()
            .filter(|name| !name.is_empty())
            .map(str::to_string)
    };
    let mut candidates = candidates.into_iter();
    match prompt_key {
        Some(key) => {
            let name = file_name(key)?;
            candidates.find(|candidate| file_name(candidate).as_deref() == Some(name.as_str()))
        }
        None => {
            let only = candidates.next()?;
            candidates.next().is_none().then_some(only)
        }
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
        PromptKind::Passphrase {
            key: prompt_key_path(trimmed),
        }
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
            remote_url: Some("https://github.com/acme/app.git".into()),
            accounts: vec![("github.com".into(), "ada".into())],
            tokens: vec![("github.com".into(), "ada".into(), "secret-token".into())],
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
                host: "github.com".into()
            }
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
    fn passphrase_prompts_match_keys_by_file_name() {
        let keys = [
            "C:\\Users\\ada\\.ssh\\id_ed25519",
            "/Users/ada/.ssh/signing",
        ];
        assert_eq!(
            matching_key(Some("/c/Users/ada/.ssh/id_ed25519"), keys),
            Some("C:\\Users\\ada\\.ssh\\id_ed25519")
        );
        assert_eq!(
            matching_key(Some("/tmp/signing"), keys),
            Some("/Users/ada/.ssh/signing")
        );
        assert_eq!(matching_key(Some("/Users/ada/.ssh/other"), keys), None);
        assert_eq!(matching_key(None, keys), None);
        assert_eq!(
            matching_key(None, ["/Users/ada/.ssh/signing"]),
            Some("/Users/ada/.ssh/signing")
        );
        assert_eq!(matching_key(None, []), None);
    }
}
