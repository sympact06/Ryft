use std::{
    ffi::{OsStr, OsString},
    fmt, fs,
    path::{Component, Path, PathBuf},
    sync::{Arc, atomic::AtomicBool},
};

use git2::Oid;

use crate::{
    CommandErrorKind, CommandOutput, ExecContext, GitCli, GitError, Progress, RepoLocation,
    RunOptions, UndoEntry, restore::RestoreExpectation,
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

/// How a local merge combines the branches.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MergeMode {
    /// Whatever Git's configuration says, such as `merge.ff`.
    #[default]
    Default,
    FastForwardOnly,
    /// A merge commit even when a fast-forward is possible.
    NoFastForward,
    /// The changes staged on the current branch, without a commit or a move
    /// of HEAD.
    Squash,
}

impl MergeMode {
    pub const ALL: [MergeMode; 4] = [
        MergeMode::Default,
        MergeMode::FastForwardOnly,
        MergeMode::NoFastForward,
        MergeMode::Squash,
    ];

    pub fn label(self) -> &'static str {
        match self {
            MergeMode::Default => "Git default",
            MergeMode::FastForwardOnly => "Fast-forward only",
            MergeMode::NoFastForward => "Create a merge commit",
            MergeMode::Squash => "Squash into staged changes",
        }
    }

    fn flags(self) -> &'static [&'static str] {
        match self {
            MergeMode::Default => &[],
            MergeMode::FastForwardOnly => &["--ff-only"],
            MergeMode::NoFastForward => &["--no-ff"],
            // `--ff` overrides a `merge.ff = false` that refuses a squash;
            // an ignored file in the way stops it instead of being replaced.
            MergeMode::Squash => &["--squash", "--ff", "--no-overwrite-ignore"],
        }
    }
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
    #[cfg(feature = "compose-commits-preview")]
    ComposeCommits(Arc<crate::ComposePlan>),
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
    /// `expected` is the tip the user confirmed deleting; the deletion is
    /// refused when the branch points elsewhere by the time it runs.
    DeleteBranch {
        name: String,
        force: bool,
        expected: Option<Oid>,
    },
    /// `expected` is the remote-tracking tip the user confirmed deleting; the
    /// push is refused when the local copy or the remote branch moved.
    DeleteRemoteBranch {
        remote: String,
        branch: String,
        expected: Option<Oid>,
    },
    Fetch,
    /// Fetches a GitHub pull request's head into a new local branch.
    FetchPullRequest {
        remote: String,
        number: u64,
        branch: String,
    },
    Pull(PullStrategy),
    /// Pulls `branch` from `remote` for a branch without an upstream, which
    /// it then tracks. `allow_unrelated` merges a history that shares no
    /// commit with the current branch, such as a remote created with its own
    /// first commit.
    PullFrom {
        remote: String,
        branch: String,
        strategy: PullStrategy,
        allow_unrelated: bool,
    },
    /// Rewrites the repository in `ObjectFormat`, SHA-1 or SHA-256; refused
    /// when the repository already uses it.
    ConvertObjectFormat(git2::ObjectFormat),
    /// With `expected_local`, the push is refused when `local_branch` no
    /// longer points at that commit, the one the user approved.
    Push {
        remote: String,
        local_branch: String,
        remote_branch: String,
        set_upstream: bool,
        expected_local: Option<Oid>,
    },
    /// Replaces `remote_branch` on `remote` with `expected_local`, the tip of
    /// `local_branch` the user confirmed, only while the remote branch is
    /// still at `expected_remote`, the upstream tip the confirmation showed.
    PushWithLease {
        remote: String,
        local_branch: String,
        remote_branch: String,
        expected_local: Oid,
        expected_remote: Oid,
    },
    /// Merges `reference`, a full ref such as `refs/heads/topic`, into the
    /// checked-out branch. The merge runs only while `reference` is still at
    /// `expected_source` and HEAD is still `target_branch` (`None`: detached)
    /// at `expected_target` (`None`: unborn), the state the user confirmed.
    Merge {
        reference: String,
        mode: MergeMode,
        expected_source: Oid,
        target_branch: Option<String>,
        expected_target: Option<Oid>,
    },
    Rebase {
        onto: String,
    },
    /// Rewrites the commits after `base` by `entries`. `head` is the HEAD the
    /// plan was built from: the rebase is refused when HEAD moved, and the
    /// sequence editor refuses a todo list that doesn't match the plan.
    InteractiveRebase {
        base: Oid,
        head: Oid,
        entries: Vec<RebaseEntry>,
        helpers: HelperCommands,
    },
    /// Applies `oids` in order, oldest first. `mainline` picks a single
    /// merge commit against its first parent.
    CherryPick {
        oids: Vec<Oid>,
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
    /// `expected` is the stash the user confirmed dropping at `index`.
    StashDrop {
        index: usize,
        expected: Option<Oid>,
    },
    Continue(SequenceKind, Option<HelperCommands>),
    Abort(SequenceKind),
    /// Skips the commit a rebase, cherry-pick or revert stopped on, such as
    /// one that became empty.
    Skip(SequenceKind),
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
    /// `expected` is the HEAD the user saw when confirming the reset.
    Reset {
        target: String,
        mode: ResetMode,
        expected: Option<Oid>,
    },
    /// Applies a partial patch of the index or working tree (hunks or lines)
    /// to the single file at `path`.
    ApplyPatch {
        patch: Vec<u8>,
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
    /// Writes the version of `source_path` at `oid` to `path` in the working
    /// tree, unstaged. `source_path` is the older name of a file renamed
    /// since; `expected` is the state the preview showed, which the restore
    /// requires.
    RestoreFile {
        oid: Oid,
        source_path: String,
        path: String,
        expected: RestoreExpectation,
    },
    Undo(UndoEntry),
    Redo(UndoEntry),
}

impl Operation {
    /// The operation's name in telemetry. Exhaustive on purpose: a new
    /// operation doesn't compile until it has a name, which also goes in the
    /// website's catalog.
    pub fn telemetry_kind(&self) -> &'static str {
        match self {
            Operation::Stage(_) => "stage",
            Operation::StageAll => "stage_all",
            Operation::Unstage(_) => "unstage",
            Operation::UnstageAll => "unstage_all",
            Operation::Discard { .. } => "discard",
            Operation::Commit { .. } => "commit",
            #[cfg(feature = "compose-commits-preview")]
            Operation::ComposeCommits(_) => "compose_commits",
            Operation::CreateBranch { .. } => "create_branch",
            Operation::Switch(_) => "switch",
            Operation::StashAndSwitch(_) => "stash_and_switch",
            Operation::RenameBranch { .. } => "rename_branch",
            Operation::DeleteBranch { .. } => "delete_branch",
            Operation::DeleteRemoteBranch { .. } => "delete_remote_branch",
            Operation::Fetch => "fetch",
            Operation::FetchPullRequest { .. } => "fetch_pull_request",
            Operation::Pull(_) => "pull",
            Operation::PullFrom {
                allow_unrelated: false,
                ..
            } => "pull_from",
            Operation::PullFrom {
                allow_unrelated: true,
                ..
            } => "combine_histories",
            Operation::ConvertObjectFormat(_) => "convert_object_format",
            Operation::Push { .. } => "push",
            Operation::PushWithLease { .. } => "push_with_lease",
            Operation::Merge { .. } => "merge",
            Operation::Rebase { .. } => "rebase",
            Operation::InteractiveRebase { .. } => "interactive_rebase",
            Operation::CherryPick { .. } => "cherry_pick",
            Operation::Revert { .. } => "revert",
            Operation::StashPush { .. } => "stash_push",
            Operation::StashApply(_) => "stash_apply",
            Operation::StashPop(_) => "stash_pop",
            Operation::StashDrop { .. } => "stash_drop",
            Operation::Continue(..) => "continue",
            Operation::Abort(_) => "abort",
            Operation::Skip(_) => "skip",
            Operation::MarkResolved(_) => "mark_resolved",
            Operation::TakeSide { .. } => "take_side",
            Operation::SetLocalConfig(_) => "set_local_config",
            Operation::AddRemote { .. } => "add_remote",
            Operation::SetRemoteUrl { .. } => "set_remote_url",
            Operation::RemoveRemote { .. } => "remove_remote",
            Operation::CreateTag { .. } => "create_tag",
            Operation::DeleteTag { .. } => "delete_tag",
            Operation::PushTag { .. } => "push_tag",
            Operation::DeleteRemoteTag { .. } => "delete_remote_tag",
            Operation::Reset { .. } => "reset",
            Operation::ApplyPatch { .. } => "apply_patch",
            Operation::SubmoduleUpdate { .. } => "submodule_update",
            Operation::AddWorktree { .. } => "add_worktree",
            Operation::RemoveWorktree { .. } => "remove_worktree",
            Operation::PruneWorktrees => "prune_worktrees",
            Operation::LfsPull => "lfs_pull",
            Operation::IgnorePath { .. } => "ignore_path",
            Operation::RestoreFile { .. } => "restore_file",
            Operation::Undo(_) => "undo",
            Operation::Redo(_) => "redo",
        }
    }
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OperationOutcome {
    Done,
    StashPopConflicted,
    #[cfg(feature = "compose-commits-preview")]
    Composed(crate::ComposeOutcome),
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
            #[cfg(feature = "compose-commits-preview")]
            Operation::ComposeCommits(_) => "Compose commits".into(),
            Operation::CreateBranch { name, .. } => format!("Create branch {name}"),
            Operation::Switch(target) | Operation::StashAndSwitch(target) => {
                format!("Switch to {target}")
            }
            Operation::RenameBranch { new, .. } => format!("Rename branch to {new}"),
            Operation::DeleteBranch { name, .. } => format!("Delete branch {name}"),
            Operation::DeleteRemoteBranch { remote, branch, .. } => {
                format!("Delete {remote}/{branch}")
            }
            Operation::Fetch => "Fetch".into(),
            Operation::FetchPullRequest { number, .. } => format!("Fetch pull request #{number}"),
            Operation::Pull(_)
            | Operation::PullFrom {
                allow_unrelated: false,
                ..
            } => "Pull".into(),
            Operation::PullFrom {
                allow_unrelated: true,
                ..
            } => "Combine histories".into(),
            Operation::ConvertObjectFormat(target) => {
                format!("Convert to {}", crate::object_format_name(*target))
            }
            Operation::Push { .. } => "Push".into(),
            Operation::PushWithLease { .. } => "Force push".into(),
            Operation::Merge {
                reference,
                mode: MergeMode::Squash,
                ..
            } => format!("Squash {}", short_ref_name(reference)),
            Operation::Merge { reference, .. } => format!("Merge {}", short_ref_name(reference)),
            Operation::Rebase { onto } => format!("Rebase onto {onto}"),
            Operation::InteractiveRebase { .. } => "Interactive rebase".into(),
            Operation::CherryPick { .. } => "Cherry-pick".into(),
            Operation::Revert { .. } => "Revert".into(),
            Operation::StashPush { .. } => "Stash changes".into(),
            Operation::StashApply(index) => format!("Apply stash@{{{index}}}"),
            Operation::StashPop(index) => format!("Pop stash@{{{index}}}"),
            Operation::StashDrop { index, .. } => format!("Drop stash@{{{index}}}"),
            Operation::Continue(kind, _) => format!("Continue {}", kind.label().to_lowercase()),
            Operation::Abort(kind) => format!("Abort {}", kind.label().to_lowercase()),
            Operation::Skip(_) => "Skip commit".into(),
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
            Operation::RestoreFile { path, .. } => format!("Restore {path}"),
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
                | Operation::PullFrom { .. }
                | Operation::Push { .. }
                | Operation::PushWithLease { .. }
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
            #[cfg(feature = "compose-commits-preview")]
            Operation::ComposeCommits(plan) => {
                return crate::run_compose(git, location, context, plan, runner.cancel)
                    .map(OperationOutcome::Composed);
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
                let previous = resolve(&location.workdir, "refs/stash")?;
                runner.run(&["stash", "push", "-u", "-m", &message])?;
                // Without local changes `stash push` saves nothing and still succeeds.
                let stash =
                    resolve(&location.workdir, "refs/stash")?.filter(|top| Some(*top) != previous);
                let arguments = switch_args(target);
                let arguments: Vec<&str> = arguments.iter().map(String::as_str).collect();
                if let Err(error) = runner.run(&arguments) {
                    if let Some(stash) = stash
                        && let Err(restore) = restore_stash(&mut runner, &location.workdir, stash)
                    {
                        tracing::warn!("couldn't restore the auto-stash: {restore}");
                    }
                    return Err(error);
                }
                if let Some(stash) = stash {
                    match restore_stash(&mut runner, &location.workdir, stash) {
                        Ok(()) => {}
                        Err(error) if error.command_kind() == Some(CommandErrorKind::Conflict) => {
                            return Ok(OperationOutcome::StashPopConflicted);
                        }
                        Err(error) => return Err(error),
                    }
                }
            }
            Operation::RenameBranch { old, new } => {
                runner.run(&["branch", "-m", old, new])?;
            }
            Operation::DeleteBranch {
                name,
                force,
                expected,
            } => {
                let reference = format!("refs/heads/{name}");
                require_unchanged(&location.workdir, &reference, *expected, name)?;
                runner.run(&["branch", if *force { "-D" } else { "-d" }, name])?;
            }
            Operation::DeleteRemoteBranch {
                remote,
                branch,
                expected,
            } => match expected {
                Some(expected) => {
                    let tracking = format!("refs/remotes/{remote}/{branch}");
                    let label = format!("{remote}/{branch}");
                    require_unchanged(&location.workdir, &tracking, Some(*expected), &label)?;
                    // The lease makes the remote refuse when its branch moved too.
                    let lease = format!("--force-with-lease=refs/heads/{branch}:{expected}");
                    runner.run(&["push", "--progress", &lease, remote, "--delete", branch])?;
                }
                None => {
                    runner.run(&["push", "--progress", remote, "--delete", branch])?;
                }
            },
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
            Operation::Reset {
                target,
                mode,
                expected,
            } => {
                require_unchanged(&location.workdir, "HEAD", *expected, "The current branch")?;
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
                    Some(patch.clone()),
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
            Operation::PullFrom {
                remote,
                branch,
                strategy,
                allow_unrelated,
            } => {
                let mode = match (allow_unrelated, strategy) {
                    // Rebasing onto an unrelated history would bury it under
                    // the local commits; a merge keeps both sides as they are.
                    (true, _) => "--no-rebase",
                    (false, PullStrategy::FastForwardIfPossible) => "--ff",
                    (false, PullStrategy::FastForwardOnly) => "--ff-only",
                    (false, PullStrategy::Rebase) => "--rebase",
                };
                let mut arguments = vec!["pull", "--progress", "--no-edit", mode];
                if *allow_unrelated {
                    arguments.push("--allow-unrelated-histories");
                }
                arguments.extend(["--", remote, branch]);
                runner.run(&arguments)?;
                let head = crate::refs::head_branch_name(&location.workdir)?;
                if let Some(head) = head
                    && !crate::upstream_is_configured(&location.workdir, &head)?
                {
                    let upstream = format!("{remote}/{branch}");
                    runner.run(&["branch", "--set-upstream-to", &upstream])?;
                }
            }
            Operation::ConvertObjectFormat(target) => {
                crate::convert_object_format(
                    git,
                    location,
                    *target,
                    context,
                    RunOptions {
                        stdin: None,
                        on_progress: runner.on_progress.take(),
                        cancel: runner.cancel.clone(),
                    },
                )?;
            }
            Operation::Push {
                remote,
                local_branch,
                remote_branch,
                set_upstream,
                expected_local,
            } => {
                require_unchanged(
                    &location.workdir,
                    &format!("refs/heads/{local_branch}"),
                    *expected_local,
                    local_branch,
                )?;
                let refspec = format!("refs/heads/{local_branch}:refs/heads/{remote_branch}");
                let mut arguments = vec!["push", "--progress"];
                if *set_upstream {
                    arguments.push("--set-upstream");
                }
                arguments.push(remote);
                arguments.push(&refspec);
                runner.run(&arguments)?;
            }
            Operation::PushWithLease {
                remote,
                local_branch,
                remote_branch,
                expected_local,
                expected_remote,
            } => {
                if remote_is_mirror(&location.workdir, remote)? {
                    return Err(GitError::Invalid(format!(
                        "{remote} is a mirror remote, so a push would publish every ref. Ryft didn't push."
                    )));
                }
                require_unchanged(
                    &location.workdir,
                    &format!("refs/heads/{local_branch}"),
                    Some(*expected_local),
                    local_branch,
                )?;
                require_unchanged(
                    &location.workdir,
                    &format!("refs/remotes/{remote}/{remote_branch}"),
                    Some(*expected_remote),
                    &format!("{remote}/{remote_branch}"),
                )?;
                // The confirmed commit, not the branch, is the source, and
                // the lease names the confirmed remote tip: a branch that
                // moved since, locally or through a fetch, can't change
                // what this push does.
                let lease =
                    format!("--force-with-lease=refs/heads/{remote_branch}:{expected_remote}");
                let refspec = format!("{expected_local}:refs/heads/{remote_branch}");
                runner.run(&[
                    "push",
                    "--progress",
                    "--no-follow-tags",
                    &lease,
                    "--",
                    remote,
                    &refspec,
                ])?;
            }
            Operation::Merge {
                reference,
                mode,
                expected_source,
                target_branch,
                expected_target,
            } => {
                check_merge(
                    &location.workdir,
                    reference,
                    *mode,
                    *expected_source,
                    target_branch,
                    *expected_target,
                )?;
                let name = merge_name(&location.workdir, reference)?;
                let mut arguments = vec!["merge", "--no-edit"];
                arguments.extend(mode.flags());
                arguments.push(name);
                runner.run(&arguments)?;
            }
            Operation::Rebase { onto } => {
                runner.run(&["rebase", onto])?;
            }
            Operation::InteractiveRebase {
                base,
                head,
                entries,
                helpers,
            } => {
                if resolve(&location.workdir, "HEAD")? != Some(*head) {
                    return Err(GitError::Invalid(
                        "The branch changed after you planned the rebase, so Ryft didn't start it. Plan it again."
                            .to_string(),
                    ));
                }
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
            Operation::CherryPick { oids, mainline } => {
                let oids: Vec<String> = oids.iter().map(Oid::to_string).collect();
                let mut arguments = vec!["cherry-pick"];
                if *mainline {
                    arguments.extend(["-m", "1"]);
                }
                arguments.extend(oids.iter().map(String::as_str));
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
            Operation::StashDrop { index, expected } => {
                if let Some(expected) = expected
                    && stash_oids(&location.workdir)?.get(*index) != Some(expected)
                {
                    return Err(changed_since_confirmed(&format!("stash@{{{index}}}")));
                }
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
            Operation::Skip(kind) => {
                runner.run(&[kind.command(), "--skip"])?;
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
            Operation::RestoreFile {
                oid,
                source_path,
                path,
                expected,
            } => {
                crate::restore::run_restore(
                    git,
                    location,
                    context,
                    *oid,
                    source_path,
                    path,
                    expected,
                )?;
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

/// The commit `reference` points at, or `None` when it doesn't exist.
fn resolve(workdir: &Path, reference: &str) -> Result<Option<Oid>, GitError> {
    match git2::Repository::open(workdir)?.refname_to_id(reference) {
        Ok(oid) => Ok(Some(oid)),
        Err(error) if error.code() == git2::ErrorCode::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// The stash commits from `stash@{0}` down.
fn stash_oids(workdir: &Path) -> Result<Vec<Oid>, GitError> {
    let mut repository = git2::Repository::open(workdir)?;
    let mut oids = Vec::new();
    repository.stash_foreach(|_, _, oid| {
        oids.push(*oid);
        true
    })?;
    Ok(oids)
}

/// Whether `remote` is configured with `mirror`, which makes a push publish
/// every ref instead of the one named.
fn remote_is_mirror(workdir: &Path, remote: &str) -> Result<bool, GitError> {
    let config = git2::Repository::open(workdir)?.config()?;
    match config.get_bool(&format!("remote.{remote}.mirror")) {
        Ok(mirror) => Ok(mirror),
        Err(error) if error.code() == git2::ErrorCode::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// The name Git shows for the full ref `reference`: `topic` for
/// `refs/heads/topic`, `origin/main` for `refs/remotes/origin/main`.
pub fn short_ref_name(reference: &str) -> &str {
    ["refs/heads/", "refs/remotes/", "refs/tags/"]
        .iter()
        .find_map(|prefix| reference.strip_prefix(prefix))
        .unwrap_or(reference)
}

/// The name to give `git merge` for the full ref `reference`: its short
/// name, which Git puts in the merge message, unless another ref has that
/// name too and Git would pick that one; then the full ref.
fn merge_name<'a>(workdir: &Path, reference: &'a str) -> Result<&'a str, GitError> {
    let short = short_ref_name(reference);
    if short == reference {
        return Ok(reference);
    }
    let repository = git2::Repository::open(workdir)?;
    // The refs Git tries for a short name, in its order.
    let candidates = [
        format!("refs/{short}"),
        format!("refs/tags/{short}"),
        format!("refs/heads/{short}"),
        format!("refs/remotes/{short}"),
        format!("refs/remotes/{short}/HEAD"),
    ];
    let ambiguous = repository.path().join(short).is_file()
        || candidates
            .iter()
            .filter(|candidate| candidate.as_str() != reference)
            .any(|candidate| repository.find_reference(candidate).is_ok());
    Ok(if ambiguous { reference } else { short })
}

/// Refuses a merge whose branches moved since the user confirmed it, and a
/// fast-forward or squash that can't run cleanly, before Git changes
/// anything.
fn check_merge(
    workdir: &Path,
    reference: &str,
    mode: MergeMode,
    expected_source: Oid,
    target_branch: &Option<String>,
    expected_target: Option<Oid>,
) -> Result<(), GitError> {
    let repository = git2::Repository::open(workdir)?;
    let source = match repository.refname_to_id(reference) {
        Ok(oid) => Some(oid),
        Err(error) if error.code() == git2::ErrorCode::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    // Another branch at the same commit isn't the confirmed target.
    if source != Some(expected_source)
        || crate::undo::head_position(&repository)? != (target_branch.clone(), expected_target)
    {
        return Err(GitError::Invalid(
            "The branches changed. Review the merge again.".to_string(),
        ));
    }
    match mode {
        MergeMode::FastForwardOnly => {
            if let Some(target) = expected_target
                && target != expected_source
                && !repository.graph_descendant_of(expected_source, target)?
                && !repository.graph_descendant_of(target, expected_source)?
            {
                return Err(GitError::Invalid(
                    "Can't fast-forward: the branches have diverged.".to_string(),
                ));
            }
        }
        MergeMode::Squash => {
            let refuse = |message: &str| Err(GitError::Invalid(message.to_string()));
            let Some(target) = expected_target else {
                return refuse("Commit something before squashing a branch into it.");
            };
            if repository.state() != git2::RepositoryState::Clean {
                return refuse("Finish or abort what is in progress before squashing a branch.");
            }
            let index = repository.index()?;
            if index.has_conflicts() {
                return refuse("Resolve the conflicts before squashing a branch.");
            }
            // The squash's changes would mix with work staged before it.
            let head_tree = repository.find_commit(target)?.tree()?;
            let staged = repository.diff_tree_to_index(Some(&head_tree), Some(&index), None)?;
            if staged.deltas().len() > 0 {
                return refuse(
                    "Commit or unstage your staged changes first, so the squash stages only its own.",
                );
            }
        }
        MergeMode::Default | MergeMode::NoFastForward => {}
    }
    Ok(())
}

fn changed_since_confirmed(what: &str) -> GitError {
    GitError::Invalid(format!(
        "{what} changed after you confirmed, so Ryft left it alone. Check it and try again."
    ))
}

/// Refuses to continue when `reference` no longer points at `expected`, the
/// state the user confirmed. `None` means the confirmation showed no state.
fn require_unchanged(
    workdir: &Path,
    reference: &str,
    expected: Option<Oid>,
    what: &str,
) -> Result<(), GitError> {
    match expected {
        Some(expected) if resolve(workdir, reference)? != Some(expected) => {
            Err(changed_since_confirmed(what))
        }
        _ => Ok(()),
    }
}

/// Applies the stash commit `stash` with its staged changes, then drops the
/// stash entry that holds it. A conflicting apply keeps the entry.
fn restore_stash(runner: &mut Runner, workdir: &Path, stash: Oid) -> Result<(), GitError> {
    let oid = stash.to_string();
    match runner.run(&["stash", "apply", "--index", &oid]) {
        Ok(_) => {}
        // The staged changes don't fit the new branch's index; git touched
        // nothing, so restore them as unstaged changes instead.
        Err(GitError::Command(error)) if error.stderr.contains("Try without --index") => {
            runner.run(&["stash", "apply", &oid])?;
        }
        Err(error) => return Err(error),
    }
    match stash_oids(workdir)?
        .iter()
        .position(|entry| *entry == stash)
    {
        Some(index) => {
            runner.run(&["stash", "drop", "-q", &format!("stash@{{{index}}}")])?;
        }
        None => tracing::warn!("the auto-stash {oid} was already dropped"),
    }
    Ok(())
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
    let mut components = Path::new(directory_name).components();
    let single_component = matches!(components.next(), Some(Component::Normal(_)))
        && components.next().is_none()
        && !directory_name.contains(['/', '\\']);
    if !single_component {
        return Err(GitError::Invalid(format!(
            "“{directory_name}” isn't a valid folder name"
        )));
    }
    let destination = parent.join(directory_name);
    fs::create_dir_all(parent)?;
    // Creating the folder exclusively makes it Ryft's, so a failed clone can
    // remove it without touching anything that was there before.
    if let Err(error) = fs::create_dir(&destination) {
        return Err(if error.kind() == std::io::ErrorKind::AlreadyExists {
            GitError::Invalid(format!("{} already exists", destination.display()))
        } else {
            error.into()
        });
    }
    let result = git.run(
        parent,
        &[
            OsStr::new("clone"),
            OsStr::new("--progress"),
            OsStr::new("--recurse-submodules"),
            OsStr::new(url),
            destination.as_os_str(),
        ],
        context,
        options,
    );
    // A cancelled clone is killed before git can remove its partial checkout.
    if let Err(error) = result {
        if let Err(cleanup) = fs::remove_dir_all(&destination) {
            tracing::warn!("couldn't remove {}: {cleanup}", destination.display());
        }
        return Err(error);
    }
    Ok(destination)
}

pub fn init_repository(
    git: &GitCli,
    path: &Path,
    initial_branch: &str,
    format: git2::ObjectFormat,
) -> Result<(), GitError> {
    fs::create_dir_all(path)?;
    let branch = format!("--initial-branch={initial_branch}");
    let format = match format {
        git2::ObjectFormat::Sha1 => "--object-format=sha1",
        git2::ObjectFormat::Sha256 => "--object-format=sha256",
    };
    git.run(
        path,
        &[OsStr::new("init"), OsStr::new(&branch), OsStr::new(format)],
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
