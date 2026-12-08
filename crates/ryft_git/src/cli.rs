use std::{
    ffi::{OsStr, OsString},
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use crate::{CommandError, CommandErrorKind, GitError, Identity};

const MINIMUM_VERSION: (u32, u32) = (2, 30);

#[derive(Clone, Debug)]
pub struct GitCli {
    program: PathBuf,
    path_env: Option<OsString>,
    version: String,
}

#[derive(Clone, Debug, Default)]
pub struct ExecContext {
    pub identity: Option<Identity>,
    pub config_overrides: Vec<(String, String)>,
    pub env: Vec<(String, String)>,
}

#[derive(Default)]
pub struct RunOptions<'a> {
    pub stdin: Option<Vec<u8>>,
    pub on_progress: Option<&'a mut (dyn FnMut(Progress) + Send)>,
    pub cancel: Option<Arc<AtomicBool>>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CommandOutput {
    pub stdout: String,
    pub stderr: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Progress {
    pub phase: String,
    pub percent: Option<u8>,
    pub line: String,
}

impl GitCli {
    pub fn detect(explicit: Option<&Path>, path_env: Option<OsString>) -> Result<GitCli, GitError> {
        let program = match explicit {
            Some(program) if program.components().count() > 1 => {
                if !program.exists() {
                    return Err(GitError::GitNotFound);
                }
                program.to_path_buf()
            }
            requested => {
                let name = requested.map_or(OsStr::new("git"), Path::as_os_str);
                let search_path = path_env.clone().or_else(|| std::env::var_os("PATH"));
                let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
                which::which_in(name, search_path, cwd).map_err(|_| GitError::GitNotFound)?
            }
        };
        let mut git = GitCli {
            program,
            path_env,
            version: String::new(),
        };
        let output = git.run(
            Path::new("."),
            &[OsStr::new("--version")],
            &ExecContext::default(),
            RunOptions::default(),
        )?;
        git.version = output.stdout.trim().to_string();
        match parse_version(&git.version) {
            Some(found) if found >= MINIMUM_VERSION => Ok(git),
            _ => Err(GitError::UnsupportedGitVersion { found: git.version }),
        }
    }

    pub fn program(&self) -> &Path {
        &self.program
    }

    /// The version number from `git --version`, such as `2.47.1`.
    pub fn version(&self) -> &str {
        self.version
            .strip_prefix("git version ")
            .unwrap_or(&self.version)
    }

    #[cfg(feature = "compose-commits-preview")]
    pub fn supports_compose(&self) -> bool {
        parse_version(&self.version).is_some_and(|version| version >= (2, 50))
    }

    pub fn path_env(&self) -> Option<&OsStr> {
        self.path_env.as_deref()
    }

    /// The Git LFS version from `git lfs version`, or `None` when it isn't installed.
    pub fn lfs_version(&self) -> Option<String> {
        let output = self
            .run(
                Path::new("."),
                &[OsStr::new("lfs"), OsStr::new("version")],
                &ExecContext::default(),
                RunOptions::default(),
            )
            .ok()?;
        let (_, rest) = output.stdout.split_once("git-lfs/")?;
        let version = rest.split_whitespace().next()?;
        Some(version.to_string())
    }

    pub fn command(&self, cwd: &Path, args: &[&OsStr], context: &ExecContext) -> Command {
        let mut command = Command::new(&self.program);
        command.current_dir(cwd);
        for (key, value) in &context.config_overrides {
            command.arg("-c").arg(format!("{key}={value}"));
        }
        command.args(args);
        if let Some(path) = &self.path_env {
            command.env("PATH", path);
        }
        // GIT_LITERAL_PATHSPECS is set per command by callers that pass user
        // paths: globally it breaks git's own internal pathspecs, such as the
        // `:/` that `git stash push -u` uses to clean untracked files.
        command
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("LC_MESSAGES", "C")
            .env_remove("LC_ALL")
            .env_remove("LANGUAGE");
        if let Some(identity) = &context.identity {
            command
                .env("GIT_AUTHOR_NAME", &identity.name)
                .env("GIT_AUTHOR_EMAIL", &identity.email)
                .env("GIT_COMMITTER_NAME", &identity.name)
                .env("GIT_COMMITTER_EMAIL", &identity.email);
        }
        for (key, value) in &context.env {
            command.env(key, value);
        }
        // On Windows Ryft is a GUI app without a console, so every git would
        // flash a console window of its own. A hidden console instead, which
        // hooks, ssh and credential helpers inherit from git.
        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            std::os::windows::process::CommandExt::creation_flags(&mut command, CREATE_NO_WINDOW);
        }
        command
    }

    pub fn run(
        &self,
        cwd: &Path,
        args: &[&OsStr],
        context: &ExecContext,
        options: RunOptions,
    ) -> Result<CommandOutput, GitError> {
        self.run_inner(cwd, args, context, options, false)
    }

    #[cfg(feature = "compose-commits-preview")]
    pub(crate) fn run_isolated(
        &self,
        cwd: &Path,
        args: &[&OsStr],
        context: &ExecContext,
        options: RunOptions,
    ) -> Result<CommandOutput, GitError> {
        self.run_inner(cwd, args, context, options, true)
    }

    fn run_inner(
        &self,
        cwd: &Path,
        args: &[&OsStr],
        context: &ExecContext,
        options: RunOptions,
        isolate_repository: bool,
    ) -> Result<CommandOutput, GitError> {
        let RunOptions {
            stdin,
            on_progress,
            cancel,
        } = options;
        let mut command = self.command(cwd, args, context);
        if isolate_repository {
            for name in [
                "GIT_DIR",
                "GIT_COMMON_DIR",
                "GIT_WORK_TREE",
                "GIT_INDEX_FILE",
                "GIT_NAMESPACE",
            ] {
                command.env_remove(name);
            }
            for (name, value) in &context.env {
                if name == "GIT_INDEX_FILE" {
                    command.env(name, value);
                }
            }
        }
        command
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // Hooks, ssh and credential helpers inherit git's pipes; a separate
        // process group lets cancellation stop all of them, not just git.
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        let mut child = command.spawn().map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                GitError::GitNotFound
            } else {
                GitError::Io(error)
            }
        })?;
        let child_stdin = child.stdin.take();
        let child_stdout = child.stdout.take();
        let child_stderr = child.stderr.take();
        let mut cancelled = false;

        let (status, stdout, stderr) = std::thread::scope(|scope| {
            if let (Some(mut pipe), Some(bytes)) = (child_stdin, stdin) {
                scope.spawn(move || {
                    // A process that exits without reading stdin closes the pipe;
                    // its exit status reports the real failure.
                    if let Err(error) = pipe.write_all(&bytes) {
                        tracing::debug!("git stdin closed early: {error}");
                    }
                });
            }
            let stdout_reader = scope.spawn(move || {
                let mut bytes = Vec::new();
                if let Some(mut pipe) = child_stdout
                    && let Err(error) = pipe.read_to_end(&mut bytes)
                {
                    tracing::warn!("couldn't read git stdout: {error}");
                }
                String::from_utf8_lossy(&bytes).into_owned()
            });
            let stderr_reader = scope.spawn(move || read_stderr(child_stderr, on_progress));

            let status = loop {
                match child.try_wait() {
                    Ok(Some(status)) => break Ok(status),
                    Ok(None) => {}
                    Err(error) => break Err(error),
                }
                if !cancelled
                    && cancel
                        .as_ref()
                        .is_some_and(|flag| flag.load(Ordering::Relaxed))
                {
                    cancelled = true;
                    stop_process_tree(&mut child);
                }
                std::thread::sleep(Duration::from_millis(50));
            };
            let stdout = stdout_reader.join().unwrap_or_default();
            let stderr = stderr_reader.join().unwrap_or_default();
            (status, stdout, stderr)
        });
        let status = status?;
        let arguments: Vec<String> = args
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        if cancelled {
            return Err(GitError::Command(CommandError {
                kind: CommandErrorKind::Cancelled,
                summary: "Cancelled".to_string(),
                stderr,
                args: arguments,
            }));
        }
        if !status.success() {
            return Err(command_failed(stdout, stderr, arguments));
        }
        Ok(CommandOutput { stdout, stderr })
    }

    /// Runs `git <first>` with its output fed to `git <second>`, like
    /// `git <first> | git <second>`, and reports each line the second prints
    /// as progress. A failure reports the second command's error when it
    /// failed and the first's otherwise.
    pub(crate) fn pipe(
        &self,
        cwd: &Path,
        first: &[&OsStr],
        second: &[&OsStr],
        context: &ExecContext,
        options: RunOptions,
    ) -> Result<(), GitError> {
        let RunOptions {
            stdin: _,
            mut on_progress,
            cancel,
        } = options;
        let spawn = |args: &[&OsStr], stdin: Stdio| {
            let mut command = self.command(cwd, args, context);
            command
                .stdin(stdin)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            #[cfg(unix)]
            std::os::unix::process::CommandExt::process_group(&mut command, 0);
            command.spawn().map_err(GitError::Io)
        };
        let mut producer = spawn(first, Stdio::null())?;
        let feed = producer.stdout.take().map_or_else(Stdio::null, Stdio::from);
        let mut consumer = match spawn(second, feed) {
            Ok(consumer) => consumer,
            Err(error) => {
                stop_process_tree(&mut producer);
                return Err(error);
            }
        };
        let producer_stderr = producer.stderr.take();
        let consumer_stdout = consumer.stdout.take();
        let consumer_stderr = consumer.stderr.take();
        let mut cancelled = false;
        let (statuses, producer_stderr, consumer_stderr) = std::thread::scope(|scope| {
            let read_all = |pipe: Option<std::process::ChildStderr>| {
                let mut bytes = Vec::new();
                if let Some(mut pipe) = pipe
                    && let Err(error) = pipe.read_to_end(&mut bytes)
                {
                    tracing::warn!("couldn't read git stderr: {error}");
                }
                String::from_utf8_lossy(&bytes).into_owned()
            };
            let producer_reader = scope.spawn(move || read_all(producer_stderr));
            let consumer_reader = scope.spawn(move || read_all(consumer_stderr));
            let progress_reader = scope.spawn(move || {
                let Some(pipe) = consumer_stdout else {
                    return;
                };
                for line in std::io::BufRead::lines(std::io::BufReader::new(pipe)) {
                    let Ok(line) = line else {
                        break;
                    };
                    if let Some(callback) = on_progress.as_mut()
                        && !line.trim().is_empty()
                    {
                        callback(parse_progress(&line));
                    }
                }
            });
            let mut producer_status = None;
            let mut consumer_status = None;
            let statuses = loop {
                for (child, status) in [
                    (&mut producer, &mut producer_status),
                    (&mut consumer, &mut consumer_status),
                ] {
                    if status.is_none() {
                        match child.try_wait() {
                            Ok(found) => *status = found,
                            Err(error) => return (Err(error), String::new(), String::new()),
                        }
                    }
                }
                if let (Some(producer), Some(consumer)) = (producer_status, consumer_status) {
                    break Ok((producer, consumer));
                }
                if !cancelled
                    && cancel
                        .as_ref()
                        .is_some_and(|flag| flag.load(Ordering::Relaxed))
                {
                    cancelled = true;
                    stop_process_tree(&mut producer);
                    stop_process_tree(&mut consumer);
                }
                std::thread::sleep(Duration::from_millis(50));
            };
            progress_reader.join().ok();
            let producer_stderr = producer_reader.join().unwrap_or_default();
            let consumer_stderr = consumer_reader.join().unwrap_or_default();
            (statuses, producer_stderr, consumer_stderr)
        });
        let (producer_status, consumer_status) = statuses?;
        let arguments = |args: &[&OsStr]| -> Vec<String> {
            args.iter()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect()
        };
        if cancelled {
            return Err(GitError::Command(CommandError {
                kind: CommandErrorKind::Cancelled,
                summary: "Cancelled".to_string(),
                stderr: consumer_stderr,
                args: arguments(second),
            }));
        }
        if !consumer_status.success() {
            return Err(command_failed(
                String::new(),
                consumer_stderr,
                arguments(second),
            ));
        }
        if !producer_status.success() {
            return Err(command_failed(
                String::new(),
                producer_stderr,
                arguments(first),
            ));
        }
        Ok(())
    }
}

fn command_failed(stdout: String, stderr: String, args: Vec<String>) -> GitError {
    let combined = format!("{stdout}\n{stderr}");
    let summary = first_meaningful_line(&stderr)
        .or_else(|| first_meaningful_line(&stdout))
        .unwrap_or_default();
    let details = if stderr.trim().is_empty() {
        stdout
    } else {
        stderr
    };
    GitError::Command(CommandError {
        kind: classify(&combined),
        summary,
        stderr: details,
        args,
    })
}

fn stop_process_tree(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        let group = format!("-{}", child.id());
        match Command::new("kill")
            .args(["-KILL", "--", &group])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
        {
            Ok(status) if status.success() => return,
            Ok(status) => tracing::warn!("kill {group} exited with {status}"),
            Err(error) => tracing::warn!("couldn't run kill: {error}"),
        }
    }
    if let Err(error) = child.kill() {
        tracing::warn!("couldn't stop git: {error}");
    }
}

fn read_stderr(
    pipe: Option<std::process::ChildStderr>,
    mut on_progress: Option<&mut (dyn FnMut(Progress) + Send)>,
) -> String {
    let Some(mut pipe) = pipe else {
        return String::new();
    };
    let mut transcript = StderrTranscript::default();
    let mut buffer = [0u8; 4096];
    loop {
        let count = match pipe.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => {
                tracing::warn!("couldn't read git stderr: {error}");
                break;
            }
        };
        transcript.push(&buffer[..count], &mut on_progress);
    }
    transcript.finish(&mut on_progress)
}

/// Splits git's stderr into lines, reporting each as progress. Lines ended by
/// a lone `\r` are progress redraws and only their final `\n` state is kept;
/// `\r\n` endings (ssh writes those) are ordinary lines.
#[derive(Default)]
struct StderrTranscript {
    collected: String,
    pending: Vec<u8>,
    redrawn: Option<String>,
}

impl StderrTranscript {
    fn push(&mut self, bytes: &[u8], on_progress: &mut Option<&mut (dyn FnMut(Progress) + Send)>) {
        for &byte in bytes {
            match byte {
                b'\r' => {
                    let line = self.take_pending();
                    if line.trim().is_empty() {
                        self.redrawn = None;
                    } else {
                        report(on_progress, &line);
                        self.redrawn = Some(line);
                    }
                }
                b'\n' => {
                    let line = if self.pending.is_empty() {
                        self.redrawn.take()
                    } else {
                        self.redrawn = None;
                        let line = self.take_pending();
                        report(on_progress, &line);
                        Some(line)
                    };
                    if let Some(line) = line.filter(|line| !line.trim().is_empty()) {
                        self.collected.push_str(&line);
                        self.collected.push('\n');
                    }
                }
                _ => {
                    self.redrawn = None;
                    self.pending.push(byte);
                }
            }
        }
    }

    fn take_pending(&mut self) -> String {
        let line = String::from_utf8_lossy(&self.pending).into_owned();
        self.pending.clear();
        line
    }

    fn finish(mut self, on_progress: &mut Option<&mut (dyn FnMut(Progress) + Send)>) -> String {
        if !self.pending.is_empty() {
            let line = self.take_pending();
            report(on_progress, &line);
            self.collected.push_str(&line);
        }
        self.collected
    }
}

fn report(on_progress: &mut Option<&mut (dyn FnMut(Progress) + Send)>, line: &str) {
    if let Some(callback) = on_progress.as_mut() {
        callback(parse_progress(line));
    }
}

pub(crate) fn parse_progress(line: &str) -> Progress {
    let trimmed = line.trim();
    let body = trimmed.strip_prefix("remote: ").unwrap_or(trimmed);
    if let Some((phase, rest)) = body.split_once(':')
        && !phase.is_empty()
        && phase
            .chars()
            .all(|character| character.is_ascii_alphabetic() || character == ' ')
    {
        let rest = rest.trim_start();
        let digits: String = rest
            .chars()
            .take_while(|character| character.is_ascii_digit())
            .collect();
        if !digits.is_empty()
            && rest[digits.len()..].starts_with('%')
            && let Ok(percent) = digits.parse::<u8>()
        {
            return Progress {
                phase: phase.trim().to_string(),
                percent: Some(percent.min(100)),
                line: trimmed.to_string(),
            };
        }
    }
    Progress {
        phase: body.to_string(),
        percent: None,
        line: trimmed.to_string(),
    }
}

fn first_meaningful_line(text: &str) -> Option<String> {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(|line| {
            line.strip_prefix("fatal: ")
                .or_else(|| line.strip_prefix("error: "))
                .unwrap_or(line)
                .to_string()
        })
}

pub fn classify(output: &str) -> CommandErrorKind {
    let text = output.to_lowercase();
    let contains_any = |needles: &[&str]| {
        needles
            .iter()
            .any(|needle| text.contains(&needle.to_lowercase()))
    };
    // Before rejections and network errors: over HTTP git also reports the
    // push as rejected, and over SSH as a remote it couldn't read from.
    if contains_any(&[
        "does not support this repository's hash algorithm",
        "does not support this repository's object format",
        "mismatched algorithms",
    ]) {
        CommandErrorKind::HashMismatch
    } else if contains_any(&["index.lock", ".lock': file exists"]) {
        CommandErrorKind::Locked
    } else if contains_any(&[
        "gpg failed to sign the data",
        "failed to write commit object",
        "unable to sign the tag",
        "user.signingKey needs to be set",
        "ssh-keygen -Y sign is needed",
        "incorrect passphrase supplied",
        "No private key found for public key",
        "Couldn't find key in agent",
        "invalid value for 'gpg.format'",
    ]) {
        CommandErrorKind::Signing
    } else if contains_any(&[
        "Authentication failed",
        "Permission denied (publickey",
        "could not read Username",
        "could not read Password",
        "terminal prompts disabled",
        "Invalid username or password",
        "HTTP Basic: Access denied",
        "returned error: 403",
    ]) {
        CommandErrorKind::Authentication
    } else if contains_any(&[
        "[rejected]",
        "non-fast-forward",
        "fetch first",
        "failed to push some refs",
    ]) {
        CommandErrorKind::Rejected
    } else if contains_any(&["refusing to merge unrelated histories"]) {
        CommandErrorKind::UnrelatedHistories
    } else if contains_any(&["Not possible to fast-forward", "have diverged"]) {
        CommandErrorKind::Diverged
    } else if contains_any(&[
        "would be overwritten by",
        "Please commit your changes or stash them",
    ]) {
        CommandErrorKind::WouldOverwrite
    } else if contains_any(&[
        "CONFLICT (",
        "Automatic merge failed",
        "could not apply",
        "after resolving the conflicts",
    ]) {
        CommandErrorKind::Conflict
    } else if contains_any(&["is not fully merged"]) {
        CommandErrorKind::NotFullyMerged
    } else if contains_any(&["nothing to commit", "no changes added to commit"]) {
        CommandErrorKind::NothingToCommit
    } else if contains_any(&[
        "Could not resolve host",
        "Connection timed out",
        "Connection refused",
        "Network is unreachable",
        "unable to access",
        "Could not read from remote repository",
    ]) {
        CommandErrorKind::Network
    } else {
        CommandErrorKind::Other
    }
}

fn parse_version(text: &str) -> Option<(u32, u32)> {
    let version = text.strip_prefix("git version ")?;
    let mut parts = version.split(|character: char| !character.is_ascii_digit());
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    Some((major, minor))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_git_versions() {
        assert_eq!(parse_version("git version 2.56.0"), Some((2, 56)));
        assert_eq!(
            parse_version("git version 2.39.3 (Apple Git-146)"),
            Some((2, 39))
        );
        assert_eq!(parse_version("git version 2.45.1.windows.1"), Some((2, 45)));
        assert_eq!(parse_version("nonsense"), None);
    }

    #[test]
    fn parses_progress_lines() {
        let progress = parse_progress("Receiving objects:  45% (450/1000), 1.2 MiB | 2 MiB/s");
        assert_eq!(progress.phase, "Receiving objects");
        assert_eq!(progress.percent, Some(45));
        let remote = parse_progress("remote: Counting objects: 100% (5/5), done.");
        assert_eq!(remote.phase, "Counting objects");
        assert_eq!(remote.percent, Some(100));
        let plain = parse_progress("Cloning into 'log'...");
        assert_eq!(plain.percent, None);
    }

    #[test]
    fn classifies_errors_in_priority_order() {
        assert_eq!(
            classify("fatal: Unable to create '/r/.git/index.lock': File exists."),
            CommandErrorKind::Locked
        );
        assert_eq!(
            classify(
                "git@github.com: Permission denied (publickey).\nfatal: Could not read from remote repository."
            ),
            CommandErrorKind::Authentication
        );
        assert_eq!(
            classify("error: gpg failed to sign the data\nfatal: failed to write commit object"),
            CommandErrorKind::Signing
        );
        assert_eq!(
            classify(
                "Load key \"/home/a/.ssh/id_ed25519\": incorrect passphrase supplied to decrypt private key\nfatal: failed to write commit object"
            ),
            CommandErrorKind::Signing
        );
        assert_eq!(
            classify(
                "error: invalid value for 'gpg.format': ''\nfatal: bad config variable 'gpg.format' in file '/home/a/.gitconfig' at line 6"
            ),
            CommandErrorKind::Signing
        );
        // Git 2.55 pushing a SHA-1 repository to a SHA-256 one over HTTP.
        assert_eq!(
            classify(
                "fatal: the receiving end does not support this repository's hash algorithm\nfatal: the remote end hung up unexpectedly\n ! [rejected]        main -> main (fetch first)\nerror: failed to push some refs to 'https://x/r'"
            ),
            CommandErrorKind::HashMismatch
        );
        assert_eq!(
            classify(
                "fatal: the receiving end does not support this repository's hash algorithm\nfatal: Could not read from remote repository."
            ),
            CommandErrorKind::HashMismatch
        );
        assert_eq!(
            classify("fatal: mismatched algorithms: client sha1; server sha256"),
            CommandErrorKind::HashMismatch
        );
        assert_eq!(
            classify("fatal: Server does not support this repository's object format"),
            CommandErrorKind::HashMismatch
        );
        assert_eq!(
            classify(" ! [rejected]        main -> main (fetch first)"),
            CommandErrorKind::Rejected
        );
        assert_eq!(
            classify("fatal: refusing to merge unrelated histories"),
            CommandErrorKind::UnrelatedHistories
        );
        assert_eq!(
            classify("fatal: Not possible to fast-forward, aborting."),
            CommandErrorKind::Diverged
        );
        assert_eq!(
            classify(
                "error: Your local changes to the following files would be overwritten by checkout:"
            ),
            CommandErrorKind::WouldOverwrite
        );
        assert_eq!(
            classify("CONFLICT (content): Merge conflict in f.txt"),
            CommandErrorKind::Conflict
        );
        assert_eq!(
            classify("error: The branch 'x' is not fully merged."),
            CommandErrorKind::NotFullyMerged
        );
        assert_eq!(
            classify("nothing to commit, working tree clean"),
            CommandErrorKind::NothingToCommit
        );
        assert_eq!(
            classify("fatal: unable to access 'https://x/': Could not resolve host: x"),
            CommandErrorKind::Network
        );
        assert_eq!(classify("fatal: bad revision"), CommandErrorKind::Other);
    }

    #[test]
    fn transcript_keeps_crlf_lines_and_final_progress_state() {
        let mut phases = Vec::new();
        let mut on_progress = |progress: Progress| phases.push(progress.percent);
        let mut callback: Option<&mut (dyn FnMut(Progress) + Send)> = Some(&mut on_progress);
        let mut transcript = StderrTranscript::default();
        transcript.push(
            b"Cloning into 'log'...\nReceiving objects:  50% (1/2)\rReceiving objects: 100% (2/2), done.\n",
            &mut callback,
        );
        transcript.push(
            b"git@github.com: Permission denied (publickey).\r",
            &mut callback,
        );
        transcript.push(
            b"\nfatal: Could not read from remote repository.\n",
            &mut callback,
        );
        let text = transcript.finish(&mut callback);
        assert_eq!(
            text,
            "Cloning into 'log'...\nReceiving objects: 100% (2/2), done.\ngit@github.com: Permission denied (publickey).\nfatal: Could not read from remote repository.\n"
        );
        assert_eq!(classify(&text), CommandErrorKind::Authentication);
        assert!(phases.contains(&Some(50)));
    }
}
