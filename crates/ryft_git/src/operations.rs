use std::{
    ffi::{OsStr, OsString},
    fmt, fs,
    path::{Path, PathBuf},
    sync::{Arc, atomic::AtomicBool},
};

use git2::Oid;

use crate::{
    CommandErrorKind, CommandOutput, ExecContext, GitCli, GitError, Progress, RepoLocation,
    RunOptions, UndoEntry,
};

const CLEAN_CHUNK: usize = 200;
pub const REBASE_TODO_FILE: &str = "ryft-rebase-todo";
pub const REWORD_DIRECTORY: &str = "ryft-reword";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PullStrategy {
    FastForwardIfPossible,
    FastForwardOnly,
    Rebase,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SequenceKind {
    Merge,
    Rebase,
    CherryPick,
    Revert,
}

impl SequenceKind {
    fn command(self) -> &'static str {
        match self {
            SequenceKind::Merge => "merge",
            SequenceKind::Rebase => "rebase",
            SequenceKind::CherryPick => "cherry-pick",
            SequenceKind::Revert => "revert",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            SequenceKind::Merge => "Merge",
            SequenceKind::Rebase => "Rebase",
            SequenceKind::CherryPick => "Cherry-pick",
            SequenceKind::Revert => "Revert",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConflictSide {
    Ours,
    Theirs,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SwitchTarget {
    Local(String),
    Remote { remote: String, branch: String },
    Detached(Oid),
}

impl fmt::Display for SwitchTarget {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SwitchTarget::Local(name) => formatter.write_str(name),
            SwitchTarget::Remote { remote, branch } => write!(formatter, "{remote}/{branch}"),
            SwitchTarget::Detached(oid) => {
                let text = oid.to_string();
                formatter.write_str(&text[..7.min(text.len())])
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RebaseAction {
    Pick,
    Reword,
    Squash,
    Fixup,
    Drop,
}

impl RebaseAction {
    pub fn keyword(self) -> &'static str {
        match self {
            RebaseAction::Pick => "pick",
            RebaseAction::Reword => "reword",
            RebaseAction::Squash => "squash",
            RebaseAction::Fixup => "fixup",
            RebaseAction::Drop => "drop",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RebaseEntry {
    pub action: RebaseAction,
    pub oid: Oid,
    pub summary: String,
    pub new_message: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HelperCommands {
    pub sequence_editor: String,
    pub message_editor: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Operation {
    Stage(Vec<String>),
    StageAll,
    Unstage(Vec<String>),
    UnstageAll,
    Discard {
        tracked: Vec<String>,
        untracked: Vec<String>,
    },
    Commit {
        message: String,
        amend: bool,
    },
    CreateBranch {
        name: String,
        start: String,
        checkout: bool,
    },
    Switch(SwitchTarget),
    StashAndSwitch(SwitchTarget),
    RenameBranch {
        old: String,
        new: String,
    },
    DeleteBranch {
        name: String,
        force: bool,
    },
    DeleteRemoteBranch {
        remote: String,
        branch: String,
    },
    Fetch,
    /// Fetches a GitHub pull request's head into a new local branch.
    FetchPullRequest {
        remote: String,
        number: u64,
        branch: String,
    },
    Pull(PullStrategy),
    Push {
        remote: String,
        local_branch: String,
        remote_branch: String,
        set_upstream: bool,
    },
    Merge {
        reference: String,
    },
    Rebase {
        onto: String,
    },
    InteractiveRebase {
        base: Oid,
        entries: Vec<RebaseEntry>,
        helpers: HelperCommands,
    },
    CherryPick {
        oid: Oid,
        mainline: bool,
    },
    Revert {
        oid: Oid,
        mainline: bool,
    },
    StashPush {
        message: Option<String>,
        include_untracked: bool,
    },
    StashApply(usize),
    StashPop(usize),
    StashDrop(usize),
    Continue(SequenceKind, Option<HelperCommands>),
    Abort(SequenceKind),
    Skip,
    MarkResolved(Vec<String>),
    TakeSide {
        path: String,
        side: ConflictSide,
    },
    SetLocalConfig(Vec<(String, String)>),
    AddRemote {
        name: String,
        url: String,
    },
    SetRemoteUrl {
        name: String,
        url: String,
    },
    RemoveRemote {
        name: String,
    },
    /// Annotated when `message` is set; `sign` signs an annotated tag.
    CreateTag {
        name: String,
        target: String,
        message: Option<String>,
        sign: bool,
    },
    DeleteTag {
        name: String,
    },
    PushTag {
        remote: String,
        name: String,
    },
    DeleteRemoteTag {
        remote: String,
        name: String,
    },
    Reset {
        target: String,
        mode: ResetMode,
    },
    /// Applies a partial patch of the index or working tree (hunks or lines)
    /// to the single file at `path`.
    ApplyPatch {
        patch: String,
        kind: PatchKind,
        path: String,
    },
    /// Initializes and updates submodules recursively; all of them when `paths` is empty.
    SubmoduleUpdate {
        paths: Vec<String>,
    },
    /// Adds a linked worktree at `path`, on a new branch from HEAD when `create_branch`.
    AddWorktree {
        path: PathBuf,
        branch: String,
        create_branch: bool,
    },
    RemoveWorktree {
        path: PathBuf,
        force: bool,
    },
    PruneWorktrees,
    LfsPull,
    /// Appends `pattern` to the repository's top-level `.gitignore`.
    IgnorePath {
        pattern: String,
    },
    Undo(UndoEntry),
    Redo(UndoEntry),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResetMode {
    Soft,
    Mixed,
    Hard,
}

impl ResetMode {
    fn flag(self) -> &'static str {
        match self {
            ResetMode::Soft => "--soft",
            ResetMode::Mixed => "--mixed",
            ResetMode::Hard => "--hard",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ResetMode::Soft => "Soft",
            ResetMode::Mixed => "Mixed",
            ResetMode::Hard => "Hard",
        }
    }
}

/// What applying a partial patch does: `Stage` applies an unstaged patch to
/// the index, `Unstage` reverses a staged patch in the index and `Discard`
/// reverses an unstaged patch in the working tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PatchKind {
    Stage,
    Unstage,
    Discard,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OperationOutcome {
    Done,
    StashPopConflicted,
}

struct Runner<'a, 'progress> {
    git: &'a GitCli,
    cwd: &'a Path,
    context: &'a ExecContext,
    on_progress: Option<&'progress mut (dyn FnMut(Progress) + Send)>,
    cancel: Option<Arc<AtomicBool>>,
}

impl Runner<'_, '_> {
    fn run(&mut self, args: &[&str]) -> Result<CommandOutput, GitError> {
        self.run_with(args.iter().map(OsString::from).collect(), None, &[])
    }

    fn run_with(
        &mut self,
        args: Vec<OsString>,
        stdin: Option<Vec<u8>>,
        extra_env: &[(String, String)],
    ) -> Result<CommandOutput, GitError> {
        let arguments: Vec<&OsStr> = args.iter().map(OsString::as_os_str).collect();
        let options = RunOptions {
            stdin,
            on_progress: self
                .on_progress
                .as_deref_mut()
                .map(|callback| callback as &mut (dyn FnMut(Progress) + Send)),
            cancel: self.cancel.clone(),
        };
        if extra_env.is_empty() {
            self.git.run(self.cwd, &arguments, self.context, options)
        } else {
            let mut context = self.context.clone();
            context.env.extend(extra_env.iter().cloned());
            self.git.run(self.cwd, &arguments, &context, options)
        }
    }

    /// Runs `args` with the paths sent NUL-separated on stdin, so any path
    /// (spaces, leading dashes, glob characters) is passed through literally.
    fn run_with_paths(
        &mut self,
        args: &[&str],
        paths: &[String],
    ) -> Result<CommandOutput, GitError> {
        let mut arguments: Vec<OsString> = args.iter().map(OsString::from).collect();
        arguments.push("--pathspec-from-file=-".into());
        arguments.push("--pathspec-file-nul".into());
        self.run_with(arguments, Some(nul_joined(paths)), &literal_pathspecs())
    }
}

fn literal_pathspecs() -> [(String, String); 1] {
    [("GIT_LITERAL_PATHSPECS".to_string(), "1".to_string())]
}

fn nul_joined(paths: &[String]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for path in paths {
        bytes.extend_from_slice(path.as_bytes());
        bytes.push(0);
    }
    bytes
}

fn switch_args(target: &SwitchTarget) -> Vec<String> {
    match target {
        SwitchTarget::Local(name) => vec!["switch".into(), name.clone()],
        SwitchTarget::Remote { remote, branch } => {
            vec![
                "switch".into(),
                "--track".into(),
                format!("{remote}/{branch}"),
            ]
        }
        SwitchTarget::Detached(oid) => vec!["switch".into(), "--detach".into(), oid.to_string()],
    }
}

impl Operation {
    pub fn label(&self) -> String {
        match self {
            Operation::Stage(_) | Operation::StageAll => "Stage".into(),
            Operation::Unstage(_) | Operation::UnstageAll => "Unstage".into(),
            Operation::Discard { .. } => "Discard changes".into(),
            Operation::Commit { amend: false, .. } => "Commit".into(),
            Operation::Commit { amend: true, .. } => "Amend commit".into(),
            Operation::CreateBranch { name, .. } => format!("Create branch {name}"),
            Operation::Switch(target) | Operation::StashAndSwitch(target) => {
                format!("Switch to {target}")
            }
            Operation::RenameBranch { new, .. } => format!("Rename branch to {new}"),
            Operation::DeleteBranch { name, .. } => format!("Delete branch {name}"),
            Operation::DeleteRemoteBranch { remote, branch } => {
                format!("Delete {remote}/{branch}")
            }
            Operation::Fetch => "Fetch".into(),
            Operation::FetchPullRequest { number, .. } => format!("Fetch pull request #{number}"),
            Operation::Pull(_) => "Pull".into(),
            Operation::Push { .. } => "Push".into(),
            Operation::Merge { reference } => format!("Merge {reference}"),
            Operation::Rebase { onto } => format!("Rebase onto {onto}"),
            Operation::InteractiveRebase { .. } => "Interactive rebase".into(),
            Operation::CherryPick { .. } => "Cherry-pick".into(),
            Operation::Revert { .. } => "Revert".into(),
            Operation::StashPush { .. } => "Stash changes".into(),
            Operation::StashApply(index) => format!("Apply stash@{{{index}}}"),
            Operation::StashPop(index) => format!("Pop stash@{{{index}}}"),
            Operation::StashDrop(index) => format!("Drop stash@{{{index}}}"),
            Operation::Continue(kind, _) => format!("Continue {}", kind.label().to_lowercase()),
            Operation::Abort(kind) => format!("Abort {}", kind.label().to_lowercase()),
            Operation::Skip => "Skip commit".into(),
            Operation::MarkResolved(_) => "Mark resolved".into(),
            Operation::TakeSide { side, .. } => match side {
                ConflictSide::Ours => "Use ours".into(),
                ConflictSide::Theirs => "Use theirs".into(),
            },
            Operation::SetLocalConfig(_) => "Apply identity to repository".into(),
            Operation::AddRemote { name, .. } => format!("Add remote {name}"),
            Operation::SetRemoteUrl { name, .. } => format!("Update remote {name}"),
            Operation::RemoveRemote { name } => format!("Remove remote {name}"),
            Operation::CreateTag { name, .. } => format!("Create tag {name}"),
            Operation::DeleteTag { name } => format!("Delete tag {name}"),
            Operation::PushTag { name, .. } => format!("Push tag {name}"),
            Operation::DeleteRemoteTag { remote, name } => {
                format!("Delete tag {name} from {remote}")
            }
            Operation::Reset { mode, .. } => format!("Reset ({})", mode.label().to_lowercase()),
            Operation::ApplyPatch { kind, .. } => match kind {
                PatchKind::Stage => "Stage lines".into(),
                PatchKind::Unstage => "Unstage lines".into(),
                PatchKind::Discard => "Discard lines".into(),
            },
            Operation::SubmoduleUpdate { .. } => "Update submodules".into(),
            Operation::AddWorktree { branch, .. } => format!("Add worktree {branch}"),
            Operation::RemoveWorktree { path, .. } => {
                format!("Remove worktree {}", folder_name(path))
            }
            Operation::PruneWorktrees => "Prune worktrees".into(),
            Operation::LfsPull => "Pull LFS files".into(),
            Operation::IgnorePath { pattern } => format!("Ignore {pattern}"),
            Operation::Undo(entry) => format!("Undo {}", entry.label()),
            Operation::Redo(entry) => format!("Redo {}", entry.label()),
        }
    }

    pub fn is_network(&self) -> bool {
        matches!(
            self,
            Operation::Fetch
                | Operation::FetchPullRequest { .. }
                | Operation::Pull(_)
                | Operation::Push { .. }
                | Operation::DeleteRemoteBranch { .. }
                | Operation::PushTag { .. }
                | Operation::DeleteRemoteTag { .. }
                | Operation::SubmoduleUpdate { .. }
                | Operation::LfsPull
        )
    }

    pub fn run(
        &self,
        git: &GitCli,
        location: &RepoLocation,
        context: &ExecContext,
        options: RunOptions,
    ) -> Result<OperationOutcome, GitError> {
        let RunOptions {
            stdin: _,
            on_progress,
            cancel,
        } = options;
        let mut runner = Runner {
            git,
            cwd: &location.workdir,
            context,
            on_progress,
            cancel,
        };
        match self {
            Operation::Stage(paths) => {
                runner.run_with_paths(&["add", "-A"], paths)?;
            }
            Operation::StageAll => {
                runner.run(&["add", "-A"])?;
            }
            Operation::Unstage(paths) => {
                runner.run_with_paths(&["reset", "-q"], paths)?;
            }
            Operation::UnstageAll => {
                runner.run(&["reset", "-q"])?;
            }
            Operation::Discard { tracked, untracked } => {
                if !tracked.is_empty() {
                    runner.run_with_paths(&["restore", "--worktree"], tracked)?;
                }
                // `git clean` has no --pathspec-from-file; literal pathspecs come
                // from GIT_LITERAL_PATHSPECS, and `--` stops option parsing.
                for chunk in untracked.chunks(CLEAN_CHUNK) {
                    let mut arguments: Vec<OsString> = ["clean", "-f", "-q", "--"]
                        .iter()
                        .map(OsString::from)
                        .collect();
                    arguments.extend(chunk.iter().map(OsString::from));
                    runner.run_with(arguments, None, &literal_pathspecs())?;
                }
            }
            Operation::Commit { message, amend } => {
                let mut arguments: Vec<OsString> =
                    ["commit", "-F", "-"].iter().map(OsString::from).collect();
                if *amend {
                    arguments.push("--amend".into());
                }
                runner.run_with(arguments, Some(message.clone().into_bytes()), &[])?;
            }
            Operation::CreateBranch {
                name,
                start,
                checkout,
            } => {
                if *checkout {
                    runner.run(&["switch", "-c", name, start])?;
                } else {
                    runner.run(&["branch", name, start])?;
                }
            }
            Operation::Switch(target) => {
                let arguments = switch_args(target);
                let arguments: Vec<&str> = arguments.iter().map(String::as_str).collect();
                runner.run(&arguments)?;
            }
            Operation::StashAndSwitch(target) => {
                let message = format!("Ryft: auto-stash before switching to {target}");
                runner.run(&["stash", "push", "-u", "-m", &message])?;
                let arguments = switch_args(target);
                let arguments: Vec<&str> = arguments.iter().map(String::as_str).collect();
                if let Err(error) = runner.run(&arguments) {
                    if let Err(restore) = runner.run(&["stash", "pop"]) {
                        tracing::warn!("couldn't restore the auto-stash: {restore}");
                    }
                    return Err(error);
                }
                match runner.run(&["stash", "pop"]) {
                    Ok(_) => {}
                    Err(error) if error.command_kind() == Some(CommandErrorKind::Conflict) => {
                        return Ok(OperationOutcome::StashPopConflicted);
                    }
                    Err(error) => return Err(error),
                }
            }
            Operation::RenameBranch { old, new } => {
                runner.run(&["branch", "-m", old, new])?;
            }
            Operation::DeleteBranch { name, force } => {
                runner.run(&["branch", if *force { "-D" } else { "-d" }, name])?;
            }
            Operation::DeleteRemoteBranch { remote, branch } => {
                runner.run(&["push", "--progress", remote, "--delete", branch])?;
            }
            Operation::CreateTag {
                name,
                target,
                message,
                sign,
            } => match message {
                Some(message) => {
                    let kind = if *sign { "-s" } else { "-a" };
                    let arguments = ["tag", kind, "-F", "-", name, target]
                        .iter()
                        .map(OsString::from)
                        .collect();
                    runner.run_with(arguments, Some(message.clone().into_bytes()), &[])?;
                }
                None => {
                    runner.run(&["tag", name, target])?;
                }
            },
            Operation::DeleteTag { name } => {
                runner.run(&["tag", "-d", name])?;
            }
            Operation::PushTag { remote, name } => {
                let reference = format!("refs/tags/{name}");
                runner.run(&["push", "--progress", remote, &reference])?;
            }
            Operation::DeleteRemoteTag { remote, name } => {
                let reference = format!("refs/tags/{name}");
                runner.run(&["push", "--progress", remote, "--delete", &reference])?;
            }
            Operation::Reset { target, mode } => {
                runner.run(&["reset", "-q", mode.flag(), target])?;
            }
            Operation::ApplyPatch { patch, kind, .. } => {
                let mut arguments = vec!["apply", "--recount", "--whitespace=nowarn"];
                match kind {
                    PatchKind::Stage => arguments.push("--cached"),
                    PatchKind::Unstage => arguments.extend(["--cached", "-R"]),
                    PatchKind::Discard => arguments.push("-R"),
                }
                arguments.push("-");
                runner.run_with(
                    arguments.into_iter().map(OsString::from).collect(),
                    Some(patch.clone().into_bytes()),
                    &[],
                )?;
            }
            Operation::Fetch => {
                runner.run(&["fetch", "--all", "--prune", "--progress"])?;
            }
            Operation::FetchPullRequest {
                remote,
                number,
                branch,
            } => {
                let refspec = format!("pull/{number}/head:refs/heads/{branch}");
                runner.run(&["fetch", "--progress", remote, &refspec])?;
            }
            Operation::Pull(strategy) => {
                let mode = match strategy {
                    PullStrategy::FastForwardIfPossible => "--ff",
                    PullStrategy::FastForwardOnly => "--ff-only",
                    PullStrategy::Rebase => "--rebase",
                };
                runner.run(&["pull", "--progress", "--no-edit", mode])?;
            }
            Operation::Push {
                remote,
                local_branch,
                remote_branch,
                set_upstream,
            } => {
                let refspec = format!("refs/heads/{local_branch}:refs/heads/{remote_branch}");
                let mut arguments = vec!["push", "--progress"];
                if *set_upstream {
                    arguments.push("--set-upstream");
                }
                arguments.push(remote);
                arguments.push(&refspec);
                runner.run(&arguments)?;
            }
            Operation::Merge { reference } => {
                runner.run(&["merge", "--no-edit", reference])?;
            }
            Operation::Rebase { onto } => {
                runner.run(&["rebase", onto])?;
            }
            Operation::InteractiveRebase {
                base,
                entries,
                helpers,
            } => {
                let (todo_path, reword_directory) = write_rebase_plan(&location.git_dir, entries)?;
                let base = base.to_string();
                runner.run_with(
                    ["rebase", "-i", base.as_str()]
                        .iter()
                        .map(OsString::from)
                        .collect(),
                    None,
                    &[
                        (
                            "GIT_SEQUENCE_EDITOR".to_string(),
                            helpers.sequence_editor.clone(),
                        ),
                        ("GIT_EDITOR".to_string(), helpers.message_editor.clone()),
                        (
                            "RYFT_REBASE_TODO".to_string(),
                            todo_path.display().to_string(),
                        ),
                        (
                            "RYFT_REWORD_DIR".to_string(),
                            reword_directory.display().to_string(),
                        ),
                    ],
                )?;
            }
            Operation::CherryPick { oid, mainline } => {
                let oid = oid.to_string();
                let mut arguments = vec!["cherry-pick"];
                if *mainline {
                    arguments.extend(["-m", "1"]);
                }
                arguments.push(&oid);
                runner.run(&arguments)?;
            }
            Operation::Revert { oid, mainline } => {
                let oid = oid.to_string();
                let mut arguments = vec!["revert", "--no-edit"];
                if *mainline {
                    arguments.extend(["-m", "1"]);
                }
                arguments.push(&oid);
                runner.run(&arguments)?;
            }
            Operation::StashPush {
                message,
                include_untracked,
            } => {
                let mut arguments = vec!["stash", "push"];
                if *include_untracked {
                    arguments.push("-u");
                }
                if let Some(message) = message.as_deref().filter(|message| !message.is_empty()) {
                    arguments.extend(["-m", message]);
                }
                runner.run(&arguments)?;
            }
            Operation::StashApply(index) => {
                runner.run(&["stash", "apply", &format!("stash@{{{index}}}")])?;
            }
            Operation::StashPop(index) => {
                runner.run(&["stash", "pop", &format!("stash@{{{index}}}")])?;
            }
            Operation::StashDrop(index) => {
                runner.run(&["stash", "drop", &format!("stash@{{{index}}}")])?;
            }
            Operation::Continue(kind, helpers) => {
                if *kind == SequenceKind::Merge {
                    // Without an editor git keeps MERGE_MSG's "# Conflicts:" lines.
                    runner.run(&["commit", "--no-edit", "--cleanup=strip"])?;
                } else {
                    let reword_directory = location.git_dir.join(REWORD_DIRECTORY);
                    let mut env = vec![("GIT_EDITOR".to_string(), "true".to_string())];
                    if let Some(helpers) = helpers
                        && reword_directory.is_dir()
                    {
                        env = vec![
                            ("GIT_EDITOR".to_string(), helpers.message_editor.clone()),
                            (
                                "RYFT_REWORD_DIR".to_string(),
                                reword_directory.display().to_string(),
                            ),
                        ];
                    }
                    runner.run_with(
                        [kind.command(), "--continue"]
                            .iter()
                            .map(OsString::from)
                            .collect(),
                        None,
                        &env,
                    )?;
                }
            }
            Operation::Abort(kind) => {
                runner.run(&[kind.command(), "--abort"])?;
            }
            Operation::Skip => {
                runner.run(&["rebase", "--skip"])?;
            }
            Operation::MarkResolved(paths) => {
                runner.run_with_paths(&["add"], paths)?;
            }
            Operation::TakeSide { path, side } => {
                let side = match side {
                    ConflictSide::Ours => "--ours",
                    ConflictSide::Theirs => "--theirs",
                };
                for arguments in [vec!["checkout", side, "--", path], vec!["add", "--", path]] {
                    runner.run_with(
                        arguments.into_iter().map(OsString::from).collect(),
                        None,
                        &literal_pathspecs(),
                    )?;
                }
            }
            Operation::SetLocalConfig(pairs) => {
                for (key, value) in pairs {
                    runner.run(&["config", "--local", key, value])?;
                }
            }
            Operation::AddRemote { name, url } => {
                runner.run(&["remote", "add", name, url])?;
            }
            Operation::SetRemoteUrl { name, url } => {
                runner.run(&["remote", "set-url", name, url])?;
            }
            Operation::RemoveRemote { name } => {
                runner.run(&["remote", "remove", name])?;
            }
            Operation::SubmoduleUpdate { paths } => {
                let mut arguments: Vec<OsString> = [
                    "submodule",
                    "update",
                    "--init",
                    "--recursive",
                    "--progress",
                    "--",
                ]
                .iter()
                .map(OsString::from)
                .collect();
                arguments.extend(paths.iter().map(OsString::from));
                runner.run_with(arguments, None, &literal_pathspecs())?;
            }
            Operation::AddWorktree {
                path,
                branch,
                create_branch,
            } => {
                let arguments: Vec<OsString> = if *create_branch {
                    vec![
                        "worktree".into(),
                        "add".into(),
                        "-b".into(),
                        branch.into(),
                        "--".into(),
                        path.into(),
                        "HEAD".into(),
                    ]
                } else {
                    vec![
                        "worktree".into(),
                        "add".into(),
                        "--".into(),
                        path.into(),
                        branch.into(),
                    ]
                };
                runner.run_with(arguments, None, &[])?;
            }
            Operation::RemoveWorktree { path, force } => {
                let mut arguments: Vec<OsString> = vec!["worktree".into(), "remove".into()];
                if *force {
                    arguments.push("--force".into());
                }
                arguments.extend(["--".into(), path.into()]);
                runner.run_with(arguments, None, &[])?;
            }
            Operation::PruneWorktrees => {
                runner.run(&["worktree", "prune"])?;
            }
            Operation::LfsPull => {
                runner.run(&["lfs", "pull"])?;
            }
            Operation::IgnorePath { pattern } => {
                append_ignore_pattern(&location.workdir.join(".gitignore"), pattern)?;
            }
            Operation::Undo(entry) => {
                entry.undo(git, location, context)?;
            }
            Operation::Redo(entry) => {
                entry.redo(git, location, context)?;
            }
        }
        Ok(OperationOutcome::Done)
    }
}

/// The last component of `path`, or the whole path when it has none.
pub fn folder_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

fn append_ignore_pattern(gitignore: &Path, pattern: &str) -> Result<(), GitError> {
    let mut text = match fs::read_to_string(gitignore) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error.into()),
    };
    if text.lines().any(|line| line == pattern) {
        return Ok(());
    }
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(pattern);
    text.push('\n');
    fs::write(gitignore, text)?;
    Ok(())
}

/// Escapes the characters `.gitignore` treats specially in a literal path.
fn escape_ignore_pattern(path: &str) -> String {
    let mut escaped = String::with_capacity(path.len());
    for character in path.chars() {
        if matches!(character, '\\' | '*' | '?' | '[') {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    if escaped.ends_with(' ') {
        escaped.pop();
        escaped.push_str("\\ ");
    }
    escaped
}

/// The `.gitignore` patterns offered for an untracked `path`, as
/// `(menu label, pattern)`. A path ending in `/` is an untracked folder.
pub fn ignore_patterns(path: &str) -> Vec<(String, String)> {
    if path.ends_with('/') {
        return vec![(
            "This Folder".to_string(),
            format!("/{}", escape_ignore_pattern(path)),
        )];
    }
    let mut patterns = vec![(
        "This File".to_string(),
        format!("/{}", escape_ignore_pattern(path)),
    )];
    let file_name = path.rsplit('/').next().unwrap_or(path);
    if let Some((stem, extension)) = file_name.rsplit_once('.')
        && !stem.is_empty()
        && !extension.is_empty()
    {
        patterns.push((
            format!("All .{extension} Files"),
            format!("*.{}", escape_ignore_pattern(extension)),
        ));
    }
    if let Some((folder, _)) = path.rsplit_once('/') {
        patterns.push((
            format!("Folder {folder}/"),
            format!("/{}/", escape_ignore_pattern(folder)),
        ));
    }
    patterns
}

fn write_rebase_plan(
    git_dir: &Path,
    entries: &[RebaseEntry],
) -> Result<(PathBuf, PathBuf), GitError> {
    let todo_path = git_dir.join(REBASE_TODO_FILE);
    let reword_directory = git_dir.join(REWORD_DIRECTORY);
    if reword_directory.exists() {
        fs::remove_dir_all(&reword_directory)?;
    }
    let mut todo = String::new();
    for entry in entries {
        let summary = entry.summary.replace(['\n', '\r'], " ");
        todo.push_str(&format!(
            "{} {} {}\n",
            entry.action.keyword(),
            entry.oid,
            summary
        ));
        if entry.action == RebaseAction::Reword {
            fs::create_dir_all(&reword_directory)?;
            fs::write(
                reword_directory.join(format!("{}.txt", entry.oid)),
                entry.new_message.clone().unwrap_or_default(),
            )?;
        }
    }
    fs::write(&todo_path, todo)?;
    Ok((todo_path, reword_directory))
}

/// Removes the interactive-rebase plan files once no rebase is in progress.
pub fn clear_rebase_plan(git_dir: &Path) -> Result<(), GitError> {
    let todo_path = git_dir.join(REBASE_TODO_FILE);
    if todo_path.exists() {
        fs::remove_file(todo_path)?;
    }
    let reword_directory = git_dir.join(REWORD_DIRECTORY);
    if reword_directory.exists() {
        fs::remove_dir_all(reword_directory)?;
    }
    Ok(())
}

pub fn clone_repository(
    git: &GitCli,
    parent: &Path,
    url: &str,
    directory_name: &str,
    context: &ExecContext,
    options: RunOptions,
) -> Result<PathBuf, GitError> {
    let destination = parent.join(directory_name);
    if destination.exists() {
        return Err(GitError::Invalid(format!(
            "{} already exists",
            destination.display()
        )));
    }
    fs::create_dir_all(parent)?;
    let result = git.run(
        parent,
        &[
            OsStr::new("clone"),
            OsStr::new("--progress"),
            OsStr::new("--recurse-submodules"),
            OsStr::new(url),
            OsStr::new(directory_name),
        ],
        context,
        options,
    );
    // A cancelled clone is killed before git can remove its partial checkout.
    if let Err(error) = result {
        if destination.exists()
            && let Err(cleanup) = fs::remove_dir_all(&destination)
        {
            tracing::warn!("couldn't remove {}: {cleanup}", destination.display());
        }
        return Err(error);
    }
    Ok(destination)
}

pub fn init_repository(git: &GitCli, path: &Path, initial_branch: &str) -> Result<(), GitError> {
    fs::create_dir_all(path)?;
    let branch = format!("--initial-branch={initial_branch}");
    git.run(
        path,
        &[OsStr::new("init"), OsStr::new(&branch)],
        &ExecContext::default(),
        RunOptions::default(),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::ignore_patterns;

    #[test]
    fn ignore_patterns_escape_special_characters() {
        let pair = |label: &str, pattern: &str| (label.to_string(), pattern.to_string());
        assert_eq!(
            ignore_patterns("dir/a b*.png"),
            [
                pair("This File", "/dir/a b\\*.png"),
                pair("All .png Files", "*.png"),
                pair("Folder dir/", "/dir/"),
            ]
        );
        assert_eq!(
            ignore_patterns("Makefile"),
            [pair("This File", "/Makefile")]
        );
        assert_eq!(ignore_patterns(".env"), [pair("This File", "/.env")]);
        assert_eq!(
            ignore_patterns("trailing "),
            [pair("This File", "/trailing\\ ")]
        );
        assert_eq!(ignore_patterns("build/"), [pair("This Folder", "/build/")]);
    }
}
