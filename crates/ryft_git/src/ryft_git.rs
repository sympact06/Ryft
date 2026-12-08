mod cli;
#[cfg(feature = "compose-commits-preview")]
mod compose;
mod conflicts;
mod convert;
mod diff;
mod history;
mod operations;
mod refs;
mod restore;
mod signing;
mod status;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
mod undo;

use std::{
    fmt, io,
    path::{Path, PathBuf},
};

pub use cli::{CommandOutput, ExecContext, GitCli, Progress, RunOptions, classify};
#[cfg(feature = "compose-commits-preview")]
pub use compose::{
    ComposeGroup, ComposeOutcome, ComposePlan, ComposeSnapshot, ComposeUnit, ComposedCommit,
    compose_snapshot, run_compose,
};
pub use conflicts::{
    ConflictChoice, ConflictMarkerError, ConflictRegion, conflict_replacement,
    parse_conflict_markers,
};
pub use convert::{
    ConversionCheck, check_conversion, convert_object_format, object_format, object_format_name,
    other_object_format,
};
pub use diff::{
    AI_EVIDENCE_BYTES, AiPatches, FilePatch, ImageKind, MAX_PATCH_BYTES, ParsedPatch, PatchHunk,
    PatchLine, PatchOptions, PatchScope, StagedAiEvidence, StagedAiPatch, StagedAiStamp,
    ToolSource, commit_file_patch, compare_file_patch, difftool_arguments, parse_patch,
    partial_patch, staged_ai_evidence, staged_ai_stamp, staged_file_patch, unstaged_file_patch,
};
pub use git2::{ObjectFormat, Oid};
pub use history::{
    BlameLine, CommitDetails, CommitSummary, CompareDetails, CompareMode, EditRange, EditRefusal,
    FORCE_PUSH_PREVIEW_COMMITS, FileHistoryEntry, HeadReflogEntry, PrAiEvidence, PrAiTips,
    RangeCommit, Signature, Topology, blame_file, commits_in_head, edit_entries, file_history,
    force_push_preview, head_reflog, load_commit_details, load_commit_summaries,
    load_commits_range, load_compare, load_edit_range, load_rebase_range, load_topology,
    parent_count, pr_ai_evidence, pr_ai_tips, search_commits, squash_entries,
};
pub use operations::{
    ConflictSide, HelperCommands, MergeMode, Operation, OperationOutcome, PatchKind, PullStrategy,
    REBASE_TODO_FILE, REWORD_DIRECTORY, RebaseAction, RebaseEntry, ResetMode, SequenceKind,
    SwitchTarget, clear_rebase_plan, clone_repository, folder_name, ignore_patterns,
    init_repository, short_ref_name,
};
pub use refs::{
    BranchInfo, HeadState, RefKind, RefLabel, RemoteBranchInfo, RemoteInfo, RepoSnapshot,
    SequenceState, StashInfo, SubmoduleInfo, SubmoduleState, TagInfo, UpstreamInfo, WorktreeInfo,
    load_snapshot, local_branch_info, upstream_is_configured,
};
pub use restore::{
    RestoreContent, RestoreExpectation, RestoreFileKind, RestorePreview, RestoreSide,
    preview_file_restore,
};
pub use signing::{
    CommitSignature, ConfiguredSigning, GpgSecretKey, InvalidGpgFormat, SignatureCheck,
    SignatureFormat, SigningTool, SigningTools, SshPublicKey, allowed_signers_line,
    configured_signing, export_gpg_public_key, generate_gpg_key, generate_ssh_key,
    invalid_gpg_formats, invalid_gpg_formats_in, list_gpg_secret_keys, parse_gpg_secret_keys,
    parse_key_created, remove_invalid_gpg_format, signature_format, test_signing, verify_commit,
};
pub use status::{ChangeKind, ChangedFile, StatusEntry, WorkingTreeStatus, load_status};
pub use undo::{
    PendingUndo, UndoEntry, clear_undo_pins, index_differs_from_head, prepare_undo,
    release_undo_pins, sequence_finished,
};

/// Parses a full object ID in either format: 64 hex digits are SHA-256, the
/// rest parse as SHA-1 like `Oid::from_str`.
pub fn parse_oid(text: &str) -> Result<Oid, git2::Error> {
    let format = if text.len() == 64 {
        ObjectFormat::Sha256
    } else {
        ObjectFormat::Sha1
    };
    Oid::from_str_ext(text, format)
}

pub fn branch_name_is_valid(name: &str) -> bool {
    git2::Branch::name_is_valid(name).unwrap_or(false)
}

pub fn tag_name_is_valid(name: &str) -> bool {
    !name.is_empty() && git2::Reference::is_valid_name(&format!("refs/tags/{name}"))
}

#[derive(Debug, thiserror::Error)]
pub enum GitError {
    #[error("{}", .0.message())]
    Libgit2(#[from] git2::Error),
    #[error("{0}")]
    Io(#[from] io::Error),
    #[error("{0}")]
    Command(CommandError),
    #[error("Git wasn't found. Install Git 2.30 or newer, or set its path in Settings.")]
    GitNotFound,
    #[error("Ryft needs Git 2.30 or newer, but found {found}.")]
    UnsupportedGitVersion { found: String },
    #[error("Bare repositories aren't supported")]
    BareRepository,
    #[error("Not a Git repository: {}", .0.display())]
    NotARepository(PathBuf),
    #[error("{0}")]
    Invalid(String),
}

impl GitError {
    pub fn command_kind(&self) -> Option<CommandErrorKind> {
        match self {
            GitError::Command(error) => Some(error.kind),
            _ => None,
        }
    }

    /// The error's kind in telemetry: the command's kind, or the kind of an
    /// error that happened without running a command. Never its text.
    pub fn telemetry_kind(&self) -> &'static str {
        match self {
            GitError::Command(error) => error.kind.name(),
            GitError::Libgit2(_) => "libgit2",
            GitError::Io(_) => "io",
            GitError::GitNotFound | GitError::UnsupportedGitVersion { .. } => "git_not_found",
            GitError::BareRepository | GitError::NotARepository(_) => "not_a_repository",
            GitError::Invalid(_) => "invalid",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandError {
    pub kind: CommandErrorKind,
    pub summary: String,
    pub stderr: String,
    pub args: Vec<String>,
}

impl fmt::Display for CommandError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.summary.is_empty() {
            write!(formatter, "git {} failed", self.args.join(" "))
        } else {
            formatter.write_str(&self.summary)
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandErrorKind {
    Cancelled,
    Locked,
    Authentication,
    Rejected,
    Diverged,
    WouldOverwrite,
    Conflict,
    NotFullyMerged,
    NothingToCommit,
    /// Signing a commit or tag failed: a missing key, a wrong passphrase or
    /// a signing program that couldn't run.
    Signing,
    /// The remote uses the other object format (SHA-1 or SHA-256), so Git
    /// can't push or fetch between them.
    HashMismatch,
    /// A merge refused because the branches share no history, such as a new
    /// local repository and a remote created with its own first commit.
    UnrelatedHistories,
    Network,
    Other,
}

impl CommandErrorKind {
    /// The snake_case name telemetry reports.
    pub fn name(self) -> &'static str {
        match self {
            CommandErrorKind::Cancelled => "cancelled",
            CommandErrorKind::Locked => "locked",
            CommandErrorKind::Authentication => "authentication",
            CommandErrorKind::Rejected => "rejected",
            CommandErrorKind::Diverged => "diverged",
            CommandErrorKind::WouldOverwrite => "would_overwrite",
            CommandErrorKind::Conflict => "conflict",
            CommandErrorKind::NotFullyMerged => "not_fully_merged",
            CommandErrorKind::NothingToCommit => "nothing_to_commit",
            CommandErrorKind::Signing => "signing",
            CommandErrorKind::HashMismatch => "hash_mismatch",
            CommandErrorKind::UnrelatedHistories => "unrelated_histories",
            CommandErrorKind::Network => "network",
            CommandErrorKind::Other => "other",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RepoLocation {
    pub workdir: PathBuf,
    pub git_dir: PathBuf,
}

pub fn discover_repository(path: &Path) -> Result<RepoLocation, GitError> {
    let repository = git2::Repository::discover(path).map_err(|error| {
        if error.code() == git2::ErrorCode::NotFound {
            GitError::NotARepository(path.to_path_buf())
        } else {
            GitError::Libgit2(error)
        }
    })?;
    if repository.is_bare() {
        return Err(GitError::BareRepository);
    }
    let workdir = repository
        .workdir()
        .ok_or(GitError::BareRepository)?
        .to_path_buf();
    Ok(RepoLocation {
        workdir: strip_trailing_separator(workdir),
        git_dir: strip_trailing_separator(repository.path().to_path_buf()),
    })
}

fn strip_trailing_separator(path: PathBuf) -> PathBuf {
    path.components().collect()
}

/// The repository's shared git directory, which linked worktrees have in common.
pub fn common_dir(workdir: &Path) -> Result<PathBuf, GitError> {
    let repository = git2::Repository::open(workdir)?;
    Ok(strip_trailing_separator(
        repository.commondir().to_path_buf(),
    ))
}

pub fn is_lfs_path(workdir: &Path, path: &str) -> bool {
    match git2::Repository::open(workdir) {
        Ok(repository) => status::is_lfs(&repository, path),
        Err(error) => {
            tracing::warn!("couldn't open {}: {error}", workdir.display());
            false
        }
    }
}

pub fn uses_lfs(workdir: &Path) -> bool {
    std::fs::read_to_string(workdir.join(".gitattributes"))
        .is_ok_and(|attributes| attributes.lines().any(|line| line.contains("filter=lfs")))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    pub name: String,
    pub email: String,
}

pub fn global_identity() -> Option<Identity> {
    let config = git2::Config::open_default().ok()?;
    identity_from_config(&config)
}

pub(crate) fn identity_from_config(config: &git2::Config) -> Option<Identity> {
    let name = config.get_string("user.name").ok()?;
    let email = config.get_string("user.email").ok()?;
    Some(Identity { name, email })
}

/// The `user.email` the repository's own configuration sets, which says
/// which identity it belongs to; `None` when only global settings apply.
pub fn repository_email(workdir: &Path) -> Option<String> {
    let repository = git2::Repository::open(workdir).ok()?;
    let config = repository
        .config()
        .ok()?
        .open_level(git2::ConfigLevel::Local)
        .ok()?;
    config
        .get_string("user.email")
        .ok()
        .filter(|email| !email.trim().is_empty())
}

pub fn head_oid(workdir: &Path) -> Result<Option<Oid>, GitError> {
    let repository = git2::Repository::open(workdir)?;
    Ok(repository.head().ok().and_then(|head| head.target()))
}

/// Answers `.gitignore` questions for the file watcher from any thread.
pub struct IgnoreChecker {
    repository: std::sync::Mutex<git2::Repository>,
}

impl IgnoreChecker {
    pub fn open(workdir: &Path) -> Result<IgnoreChecker, GitError> {
        Ok(IgnoreChecker {
            repository: std::sync::Mutex::new(git2::Repository::open(workdir)?),
        })
    }

    pub fn is_ignored(&self, relative_path: &Path) -> bool {
        let repository = self
            .repository
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        repository.is_path_ignored(relative_path).unwrap_or(false)
    }
}
