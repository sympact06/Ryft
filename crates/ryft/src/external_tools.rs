//! Opening a terminal and the diff or merge tool from the user's Git
//! configuration.

use std::{
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
};

use gpui_kit::component::{WindowExt as _, notification::Notification};
use gpui_kit::{AppContext as _, Context, Entity, Window};
use ryft_git::{ExecContext, GitCli, GitError, RunOptions, ToolSource, difftool_arguments};
use ryft_telemetry::{
    Event,
    event::{ErrorArea, ExternalTool, Outcome},
};

use crate::{
    ResultExt as _,
    repository::{FileSource, Repository},
    workspace::AppServices,
};

/// A program to start, with its arguments and folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Invocation {
    pub program: OsString,
    pub args: Vec<OsString>,
    pub cwd: PathBuf,
    /// Windows console programs need a console of their own, since Ryft has none.
    pub new_console: bool,
}

const LINUX_TERMINALS: [&str; 5] = [
    "x-terminal-emulator",
    "gnome-terminal",
    "konsole",
    "xfce4-terminal",
    "xterm",
];

/// How to open a terminal in `dir` on `os` (`std::env::consts::OS`), with the
/// configured `app` or the platform's default. `available` reports whether a
/// program is on the PATH.
pub fn terminal_invocation(
    os: &str,
    app: Option<&str>,
    dir: &Path,
    available: impl Fn(&str) -> bool,
) -> Result<Invocation, String> {
    let invocation = |program: &str, args: Vec<OsString>, new_console| Invocation {
        program: program.into(),
        args,
        cwd: dir.to_path_buf(),
        new_console,
    };
    match os {
        "macos" => Ok(invocation(
            "open",
            vec![
                "-a".into(),
                app.unwrap_or("Terminal").into(),
                dir.as_os_str().to_owned(),
            ],
            false,
        )),
        "windows" => Ok(match app {
            Some(app) => invocation(app, Vec::new(), true),
            None if available("wt.exe") => invocation(
                "wt.exe",
                vec!["-d".into(), dir.as_os_str().to_owned()],
                false,
            ),
            None => invocation("cmd.exe", Vec::new(), true),
        }),
        _ => match app {
            Some(app) => Ok(invocation(app, Vec::new(), false)),
            None => LINUX_TERMINALS
                .into_iter()
                .find(|terminal| available(terminal))
                .map(|terminal| invocation(terminal, Vec::new(), false))
                .ok_or_else(|| {
                    "No terminal app was found. Set one in Settings → Git → Tools.".to_string()
                }),
        },
    }
}

fn spawn(invocation: &Invocation) -> std::io::Result<Child> {
    let mut command = Command::new(&invocation.program);
    command
        .args(&invocation.args)
        .current_dir(&invocation.cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    if invocation.new_console {
        const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
        std::os::windows::process::CommandExt::creation_flags(&mut command, CREATE_NEW_CONSOLE);
    }
    command.spawn()
}

/// Opens the configured terminal in `dir`.
pub fn open_terminal<T: 'static>(dir: PathBuf, window: &mut Window, cx: &mut Context<T>) {
    let app = AppServices::global(cx).settings.terminal_app.clone();
    let child = terminal_invocation(std::env::consts::OS, app.as_deref(), &dir, |name| {
        which::which(name).is_ok()
    })
    .and_then(|invocation| spawn(&invocation).map_err(|error| error.to_string()));
    match child {
        Ok(mut child) => cx
            .background_spawn(async move {
                child.wait().log_err();
            })
            .detach(),
        Err(message) => {
            crate::telemetry::error_shown(ErrorArea::ExternalTool, None, cx);
            window.push_notification(Notification::error(message).title("Open in Terminal"), cx)
        }
    }
}

/// The `git difftool` source of a diff, when it has one.
pub fn tool_source(source: FileSource) -> Option<ToolSource> {
    match source {
        FileSource::Commit(oid) | FileSource::Stash(oid) => Some(ToolSource::Commit(oid)),
        FileSource::Compare { base, target } => Some(ToolSource::Compare { base, target }),
        FileSource::Staged => Some(ToolSource::Staged),
        FileSource::Unstaged => Some(ToolSource::Unstaged),
        FileSource::Conflict | FileSource::PullRequest(_) => None,
    }
}

enum ToolFailure {
    /// No tool is configured, or it can't run without a terminal.
    Unusable(String),
    Failed(String),
}

impl From<GitError> for ToolFailure {
    fn from(error: GitError) -> Self {
        ToolFailure::Failed(error.to_string())
    }
}

/// The first of `keys` set in the Git configuration.
fn configured_tool(
    git: &GitCli,
    workdir: &Path,
    keys: &[&str],
) -> Result<Option<String>, GitError> {
    for key in keys {
        let output = git.run(
            workdir,
            &[OsStr::new("config"), OsStr::new("--get"), OsStr::new(key)],
            &ExecContext::default(),
            RunOptions::default(),
        );
        match output {
            Ok(output) if !output.stdout.trim().is_empty() => {
                return Ok(Some(output.stdout.trim().to_string()));
            }
            Ok(_) | Err(GitError::Command(_)) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(None)
}

/// Ryft has no terminal to show these tools in, and can't stop one that waits
/// for input.
fn runs_in_terminal(tool: &str) -> bool {
    tool.starts_with("vimdiff") || tool.starts_with("nvimdiff") || tool == "emerge"
}

fn run_tool(
    git: Option<GitCli>,
    workdir: &Path,
    keys: &[&str],
    unset: &str,
    arguments: impl FnOnce() -> Result<Vec<String>, GitError>,
) -> Result<(), ToolFailure> {
    let git = git.ok_or(GitError::GitNotFound)?;
    let Some(tool) = configured_tool(&git, workdir, keys)? else {
        return Err(ToolFailure::Unusable(unset.to_string()));
    };
    if runs_in_terminal(&tool) {
        return Err(ToolFailure::Unusable(format!(
            "{tool} runs in a terminal. Set a graphical tool to use it from Ryft."
        )));
    }
    let arguments = arguments()?;
    let arguments: Vec<&OsStr> = arguments.iter().map(OsStr::new).collect();
    git.run(
        workdir,
        &arguments,
        &ExecContext::default(),
        RunOptions::default(),
    )?;
    Ok(())
}

fn notify_failure(
    failure: ToolFailure,
    title: &'static str,
    window: &mut Window,
    cx: &mut gpui_kit::App,
) {
    crate::telemetry::error_shown(ErrorArea::ExternalTool, None, cx);
    let notification = match failure {
        ToolFailure::Unusable(message) => Notification::warning(message),
        ToolFailure::Failed(message) => Notification::error(message),
    };
    window.push_notification(notification.title(title), cx);
}

/// Shows one file of `source` in the diff tool from the Git configuration.
pub fn open_diff_tool<T: 'static>(
    repository: &Entity<Repository>,
    source: ToolSource,
    path: String,
    window: &mut Window,
    cx: &mut Context<T>,
) {
    let workdir = repository.read(cx).workdir().to_path_buf();
    let git = AppServices::global(cx).git.clone();
    let task = cx.background_spawn(async move {
        run_tool(
            git,
            &workdir,
            &["diff.tool", "merge.tool"],
            "No diff tool is set. Set diff.tool in your Git configuration, for example: git config --global diff.tool opendiff",
            || difftool_arguments(&workdir, source, &path),
        )
    });
    cx.spawn_in(window, async move |_, cx| {
        let result = task.await;
        cx.update(|window, cx| {
            record_launch(ExternalTool::Diff, result.is_ok(), cx);
            if let Err(failure) = result {
                notify_failure(failure, "Diff Tool", window, cx)
            }
        })
        .log_err();
    })
    .detach();
}

/// Resolves the conflicted `path` in the merge tool from the Git
/// configuration, then calls `on_exit` once the tool has closed.
pub fn open_merge_tool<T: 'static>(
    repository: &Entity<Repository>,
    path: String,
    window: &mut Window,
    cx: &mut Context<T>,
    on_exit: impl FnOnce(&mut T, &mut Window, &mut Context<T>) + 'static,
) {
    let workdir = repository.read(cx).workdir().to_path_buf();
    let git = AppServices::global(cx).git.clone();
    let task = cx.background_spawn(async move {
        run_tool(
            git,
            &workdir,
            &["merge.tool"],
            "No merge tool is set. Set merge.tool in your Git configuration, for example: git config --global merge.tool opendiff",
            || {
                Ok(vec![
                    "mergetool".to_string(),
                    "-y".to_string(),
                    "--".to_string(),
                    path,
                ])
            },
        )
    });
    cx.spawn_in(window, async move |this, cx| {
        let result = task.await;
        this.update_in(cx, |this, window, cx| {
            record_launch(ExternalTool::Merge, result.is_ok(), cx);
            match result {
                Ok(()) => {}
                Err(failure @ ToolFailure::Unusable(_)) => {
                    notify_failure(failure, "Merge Tool", window, cx);
                    return;
                }
                Err(failure) => notify_failure(failure, "Merge Tool", window, cx),
            }
            on_exit(this, window, cx);
        })
        .log_err();
    })
    .detach();
}

fn record_launch(tool: ExternalTool, succeeded: bool, cx: &mut gpui_kit::App) {
    let outcome = if succeeded {
        Outcome::Succeeded
    } else {
        Outcome::Failed
    };
    crate::telemetry::record(cx, Event::ExternalToolLaunched { tool, outcome });
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{Invocation, terminal_invocation};

    fn program(invocation: &Invocation) -> (&str, Vec<&str>, bool) {
        (
            invocation.program.to_str().unwrap(),
            invocation
                .args
                .iter()
                .map(|arg| arg.to_str().unwrap())
                .collect(),
            invocation.new_console,
        )
    }

    #[test]
    fn terminals_follow_the_platform_and_the_setting() {
        let dir = Path::new("/work/repo");
        let none = |_: &str| false;
        let macos = terminal_invocation("macos", None, dir, none).unwrap();
        assert_eq!(
            program(&macos),
            ("open", vec!["-a", "Terminal", "/work/repo"], false)
        );
        let iterm = terminal_invocation("macos", Some("iTerm"), dir, none).unwrap();
        assert_eq!(
            program(&iterm),
            ("open", vec!["-a", "iTerm", "/work/repo"], false)
        );

        let konsole_or_xterm = |name: &str| name == "konsole" || name == "xterm";
        let linux = terminal_invocation("linux", None, dir, konsole_or_xterm).unwrap();
        assert_eq!(program(&linux), ("konsole", vec![], false));
        assert_eq!(linux.cwd, dir);
        let custom = terminal_invocation("linux", Some("alacritty"), dir, none).unwrap();
        assert_eq!(program(&custom), ("alacritty", vec![], false));
        assert!(terminal_invocation("linux", None, dir, none).is_err());

        let terminal = terminal_invocation("windows", None, dir, |name| name == "wt.exe").unwrap();
        assert_eq!(
            program(&terminal),
            ("wt.exe", vec!["-d", "/work/repo"], false)
        );
        let cmd = terminal_invocation("windows", None, dir, none).unwrap();
        assert_eq!(program(&cmd), ("cmd.exe", vec![], true));
        assert_eq!(cmd.cwd, dir);
    }
}
