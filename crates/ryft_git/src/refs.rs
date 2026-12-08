use std::{
    collections::HashMap,
    hash::{DefaultHasher, Hash, Hasher},
    path::{Path, PathBuf},
};

use git2::{
    ErrorCode, ObjectFormat, Oid, ReferenceType, Repository, RepositoryState, SubmoduleIgnore,
    SubmoduleStatus, WorktreeLockStatus,
};

use crate::{GitError, Identity, identity_from_config, status::lossy, strip_trailing_separator};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepoSnapshot {
    pub head: HeadState,
    pub head_is_published: bool,
    pub local_branches: Vec<BranchInfo>,
    pub remote_branches: Vec<RemoteBranchInfo>,
    pub remotes: Vec<RemoteInfo>,
    pub tags: Vec<TagInfo>,
    pub stashes: Vec<StashInfo>,
    pub submodules: Vec<SubmoduleInfo>,
    pub worktrees: Vec<WorktreeInfo>,
    pub state: SequenceState,
    pub identity: Option<Identity>,
    pub labels_by_oid: HashMap<Oid, Vec<RefLabel>>,
    /// The branch a remote's HEAD points at, preferring `origin`; without
    /// one, `main` or `master` when such a branch exists.
    pub default_branch: Option<String>,
    pub refs_fingerprint: u64,
    /// SHA-1 or SHA-256: how the repository names its objects.
    pub object_format: ObjectFormat,
}

impl RepoSnapshot {
    pub fn head_oid(&self) -> Option<Oid> {
        match &self.head {
            HeadState::Branch { oid, .. } | HeadState::Detached { oid } => Some(*oid),
            HeadState::Unborn { .. } => None,
        }
    }

    pub fn head_branch(&self) -> Option<&str> {
        match &self.head {
            HeadState::Branch { name, .. } | HeadState::Unborn { name } => Some(name),
            HeadState::Detached { .. } => None,
        }
    }

    pub fn head_upstream(&self) -> Option<&UpstreamInfo> {
        match &self.head {
            HeadState::Branch { upstream, .. } => upstream.as_ref(),
            _ => None,
        }
    }

    pub fn local_branch(&self, name: &str) -> Option<&BranchInfo> {
        self.local_branches
            .iter()
            .find(|branch| branch.name == name)
    }

    pub fn remote_url(&self, name: &str) -> Option<&str> {
        self.remotes
            .iter()
            .find(|remote| remote.name == name)
            .map(|remote| remote.url.as_str())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HeadState {
    Branch {
        name: String,
        oid: Oid,
        upstream: Option<UpstreamInfo>,
    },
    Detached {
        oid: Oid,
    },
    Unborn {
        name: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpstreamInfo {
    pub remote: String,
    pub branch: String,
    pub oid: Oid,
    pub ahead: usize,
    pub behind: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BranchInfo {
    pub name: String,
    pub full_name: String,
    pub oid: Oid,
    pub upstream: Option<UpstreamInfo>,
    pub is_head: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteBranchInfo {
    pub remote: String,
    pub name: String,
    pub full_name: String,
    pub oid: Oid,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteInfo {
    pub name: String,
    pub url: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TagInfo {
    pub name: String,
    pub oid: Oid,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StashInfo {
    pub index: usize,
    pub message: String,
    pub oid: Oid,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubmoduleInfo {
    pub name: String,
    pub path: String,
    pub url: Option<String>,
    pub head: Option<Oid>,
    pub state: SubmoduleState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubmoduleState {
    Uninitialized,
    OutOfDate,
    Changed,
    UpToDate,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorktreeInfo {
    pub path: PathBuf,
    pub branch: Option<String>,
    pub head: Option<Oid>,
    pub is_main: bool,
    pub is_current: bool,
    pub locked: bool,
    pub prunable: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SequenceState {
    Clean,
    Merge,
    Rebase,
    CherryPick,
    Revert,
    Other(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RefKind {
    LocalBranch,
    RemoteBranch,
    Tag,
    DetachedHead,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefLabel {
    pub kind: RefKind,
    pub name: String,
    pub full_name: String,
    pub is_head: bool,
}

pub fn load_snapshot(workdir: &Path) -> Result<RepoSnapshot, GitError> {
    let mut repository = Repository::open(workdir)?;
    let mut fingerprint = DefaultHasher::new();

    let head = head_state(&repository)?;
    match &head {
        HeadState::Branch { name, oid, .. } => {
            ("branch", name.as_str(), *oid).hash(&mut fingerprint)
        }
        HeadState::Detached { oid } => ("detached", "", *oid).hash(&mut fingerprint),
        HeadState::Unborn { name } => {
            ("unborn", name.as_str(), Oid::ZERO_SHA1).hash(&mut fingerprint)
        }
    }
    let head_branch_full = match &head {
        HeadState::Branch { name, .. } => Some(format!("refs/heads/{name}")),
        _ => None,
    };

    let remotes = load_remotes(&repository)?;
    let mut remote_names: Vec<&str> = remotes.iter().map(|remote| remote.name.as_str()).collect();
    remote_names.sort_by_key(|name| std::cmp::Reverse(name.len()));

    let mut local_branches = Vec::new();
    let mut remote_branches = Vec::new();
    let mut tags = Vec::new();
    let mut pairs = Vec::new();
    let mut remote_heads = Vec::new();
    for reference in repository.references()? {
        let reference = reference?;
        let full_name = lossy(reference.name_bytes());
        if reference.kind() == Some(ReferenceType::Symbolic) {
            if let Some(remote) = full_name
                .strip_prefix("refs/remotes/")
                .and_then(|rest| rest.strip_suffix("/HEAD"))
                && let Some(target) = reference.symbolic_target_bytes().map(lossy)
                && let Some(branch) = target.strip_prefix(&format!("refs/remotes/{remote}/"))
            {
                remote_heads.push((remote.to_string(), branch.to_string()));
            }
            pairs.push((full_name, None));
            continue;
        }
        let Some(target) = reference.target() else {
            continue;
        };
        pairs.push((full_name.clone(), Some(target)));
        if let Some(name) = full_name.strip_prefix("refs/heads/") {
            let upstream = upstream_info(&repository, &full_name, target);
            local_branches.push(BranchInfo {
                name: name.to_string(),
                full_name: full_name.clone(),
                oid: target,
                upstream,
                is_head: head_branch_full.as_deref() == Some(full_name.as_str()),
            });
        } else if let Some(rest) = full_name.strip_prefix("refs/remotes/") {
            let (remote, name) = split_remote_branch(rest, &remote_names);
            remote_branches.push(RemoteBranchInfo {
                remote,
                name,
                full_name: full_name.clone(),
                oid: target,
            });
        } else if let Some(name) = full_name.strip_prefix("refs/tags/")
            && let Ok(commit) = reference.peel_to_commit()
        {
            tags.push(TagInfo {
                name: name.to_string(),
                oid: commit.id(),
            });
        }
    }
    pairs.sort();
    pairs.hash(&mut fingerprint);
    remote_heads.sort();
    remote_heads.hash(&mut fingerprint);
    local_branches.sort_by(|left, right| left.name.cmp(&right.name));
    remote_branches.sort_by(|left, right| left.full_name.cmp(&right.full_name));
    tags.sort_by(|left, right| left.name.cmp(&right.name));

    let mut stashes = Vec::new();
    repository.stash_foreach(|index, message, oid| {
        stashes.push(StashInfo {
            index,
            message: message.to_string(),
            oid: *oid,
        });
        true
    })?;

    let submodules = load_submodules(&repository)?;
    let worktrees = load_worktrees(&repository)?;

    let state = match repository.state() {
        RepositoryState::Clean => SequenceState::Clean,
        RepositoryState::Merge => SequenceState::Merge,
        RepositoryState::Rebase
        | RepositoryState::RebaseInteractive
        | RepositoryState::RebaseMerge
        | RepositoryState::ApplyMailboxOrRebase => SequenceState::Rebase,
        RepositoryState::CherryPick | RepositoryState::CherryPickSequence => {
            SequenceState::CherryPick
        }
        RepositoryState::Revert | RepositoryState::RevertSequence => SequenceState::Revert,
        RepositoryState::Bisect => SequenceState::Other("a bisect".to_string()),
        RepositoryState::ApplyMailbox => SequenceState::Other("git am".to_string()),
    };

    let identity = repository
        .config()
        .ok()
        .and_then(|config| identity_from_config(&config));

    let mut labels_by_oid: HashMap<Oid, Vec<RefLabel>> = HashMap::new();
    if let HeadState::Detached { oid } = &head {
        labels_by_oid.entry(*oid).or_default().push(RefLabel {
            kind: RefKind::DetachedHead,
            name: "HEAD".to_string(),
            full_name: "HEAD".to_string(),
            is_head: true,
        });
    }
    for branch in &local_branches {
        labels_by_oid.entry(branch.oid).or_default().push(RefLabel {
            kind: RefKind::LocalBranch,
            name: branch.name.clone(),
            full_name: branch.full_name.clone(),
            is_head: branch.is_head,
        });
    }
    for branch in &remote_branches {
        labels_by_oid.entry(branch.oid).or_default().push(RefLabel {
            kind: RefKind::RemoteBranch,
            name: format!("{}/{}", branch.remote, branch.name),
            full_name: branch.full_name.clone(),
            is_head: false,
        });
    }
    for tag in &tags {
        labels_by_oid.entry(tag.oid).or_default().push(RefLabel {
            kind: RefKind::Tag,
            name: tag.name.clone(),
            full_name: format!("refs/tags/{}", tag.name),
            is_head: false,
        });
    }

    let head_is_published = match &head {
        HeadState::Branch {
            oid,
            upstream: Some(upstream),
            ..
        } => {
            upstream.oid == *oid
                || repository
                    .graph_descendant_of(upstream.oid, *oid)
                    .unwrap_or(false)
        }
        _ => false,
    };
    let default_branch = default_branch(&remote_heads, &local_branches, &remote_branches);

    Ok(RepoSnapshot {
        head,
        head_is_published,
        local_branches,
        remote_branches,
        remotes,
        tags,
        stashes,
        submodules,
        worktrees,
        state,
        identity,
        labels_by_oid,
        default_branch,
        refs_fingerprint: fingerprint.finish(),
        object_format: repository.object_format(),
    })
}

fn default_branch(
    remote_heads: &[(String, String)],
    local_branches: &[BranchInfo],
    remote_branches: &[RemoteBranchInfo],
) -> Option<String> {
    let remote_head = remote_heads
        .iter()
        .find(|(remote, _)| remote == "origin")
        .or_else(|| remote_heads.first());
    if let Some((_, branch)) = remote_head {
        return Some(branch.clone());
    }
    ["main", "master"]
        .into_iter()
        .find(|name| {
            local_branches.iter().any(|branch| branch.name == *name)
                || remote_branches.iter().any(|branch| branch.name == *name)
        })
        .map(String::from)
}

fn load_submodules(repository: &Repository) -> Result<Vec<SubmoduleInfo>, GitError> {
    let mut submodules = Vec::new();
    for submodule in repository.submodules()? {
        let name = lossy(submodule.name_bytes());
        let state = match repository.submodule_status(&name, SubmoduleIgnore::None) {
            Ok(status) => submodule_state(status),
            Err(error) => {
                tracing::warn!("couldn't read the status of submodule {name}: {error}");
                SubmoduleState::Uninitialized
            }
        };
        submodules.push(SubmoduleInfo {
            path: submodule.path().to_string_lossy().into_owned(),
            url: submodule.opt_url_bytes().map(lossy),
            head: submodule.workdir_id(),
            name,
            state,
        });
    }
    submodules.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(submodules)
}

fn submodule_state(status: SubmoduleStatus) -> SubmoduleState {
    if status.contains(SubmoduleStatus::WD_UNINITIALIZED)
        || !status.contains(SubmoduleStatus::IN_WD)
    {
        SubmoduleState::Uninitialized
    } else if status.contains(SubmoduleStatus::WD_MODIFIED) {
        SubmoduleState::OutOfDate
    } else if status.intersects(
        SubmoduleStatus::WD_INDEX_MODIFIED
            | SubmoduleStatus::WD_WD_MODIFIED
            | SubmoduleStatus::WD_UNTRACKED,
    ) {
        SubmoduleState::Changed
    } else {
        SubmoduleState::UpToDate
    }
}

fn load_worktrees(repository: &Repository) -> Result<Vec<WorktreeInfo>, GitError> {
    let opened_main;
    let main = if repository.is_worktree() {
        opened_main = Repository::open(repository.commondir())?;
        &opened_main
    } else {
        repository
    };
    let names = main.worktrees()?;
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let current = repository.workdir().map(Path::to_path_buf);
    let is_current = |path: &Path| {
        let Some(current) = &current else {
            return false;
        };
        match (std::fs::canonicalize(path), std::fs::canonicalize(current)) {
            (Ok(path), Ok(current)) => path == current,
            _ => {
                strip_trailing_separator(path.to_path_buf())
                    == strip_trailing_separator(current.clone())
            }
        }
    };

    let mut worktrees = Vec::new();
    if let Some(workdir) = main.workdir() {
        let (branch, head) = head_of(main);
        worktrees.push(WorktreeInfo {
            path: strip_trailing_separator(workdir.to_path_buf()),
            branch,
            head,
            is_main: true,
            is_current: is_current(workdir),
            locked: false,
            prunable: false,
        });
    }
    for name in names.iter_bytes().map(lossy) {
        let worktree = main.find_worktree(&name)?;
        let prunable = worktree.validate().is_err();
        let (branch, head) = if prunable {
            (None, None)
        } else {
            match Repository::open_from_worktree(&worktree) {
                Ok(opened) => head_of(&opened),
                Err(error) => {
                    tracing::warn!("couldn't open worktree {name}: {error}");
                    (None, None)
                }
            }
        };
        worktrees.push(WorktreeInfo {
            path: strip_trailing_separator(worktree.path().to_path_buf()),
            branch,
            head,
            is_main: false,
            is_current: is_current(worktree.path()),
            locked: !matches!(worktree.is_locked(), Ok(WorktreeLockStatus::Unlocked)),
            prunable,
        });
    }
    Ok(worktrees)
}

/// The checked-out branch and commit; both `None` for an unborn branch.
fn head_of(repository: &Repository) -> (Option<String>, Option<Oid>) {
    let Ok(head) = repository.head() else {
        return (None, None);
    };
    let branch = head.is_branch().then(|| head.shorthand_bytes()).map(lossy);
    (branch, head.target())
}

/// The checked-out branch, born or not; `None` when HEAD is detached.
pub(crate) fn head_branch_name(workdir: &Path) -> Result<Option<String>, GitError> {
    Ok(match head_state(&Repository::open(workdir)?)? {
        HeadState::Branch { name, .. } | HeadState::Unborn { name } => Some(name),
        HeadState::Detached { .. } => None,
    })
}

fn head_state(repository: &Repository) -> Result<HeadState, GitError> {
    match repository.head() {
        Ok(head) => {
            let oid = head
                .target()
                .ok_or_else(|| GitError::Invalid("HEAD doesn't point to a commit".to_string()))?;
            if repository.head_detached()? {
                return Ok(HeadState::Detached { oid });
            }
            let full_name = lossy(head.name_bytes());
            let name = full_name
                .strip_prefix("refs/heads/")
                .unwrap_or(&full_name)
                .to_string();
            let upstream = upstream_info(repository, &full_name, oid);
            Ok(HeadState::Branch {
                name,
                oid,
                upstream,
            })
        }
        Err(error)
            if error.code() == ErrorCode::UnbornBranch || error.code() == ErrorCode::NotFound =>
        {
            let head = repository.find_reference("HEAD")?;
            let target = head.symbolic_target_bytes().map(lossy).unwrap_or_default();
            Ok(HeadState::Unborn {
                name: target
                    .strip_prefix("refs/heads/")
                    .unwrap_or(&target)
                    .to_string(),
            })
        }
        Err(error) => Err(error.into()),
    }
}

/// Whether the local branch `name` has an upstream in its configuration,
/// even one whose remote-tracking branch hasn't been fetched yet, which the
/// snapshot leaves out.
pub fn upstream_is_configured(workdir: &Path, name: &str) -> Result<bool, GitError> {
    let repository = Repository::open(workdir)?;
    match repository.branch_upstream_name(&format!("refs/heads/{name}")) {
        Ok(_) => Ok(true),
        Err(error) if error.code() == ErrorCode::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

pub fn local_branch_info(workdir: &Path, name: &str) -> Result<BranchInfo, GitError> {
    let repository = Repository::open(workdir)?;
    let full_name = format!("refs/heads/{name}");
    let oid = repository.refname_to_id(&full_name)?;
    let upstream = upstream_info(&repository, &full_name, oid);
    let is_head = repository.head()?.name()? == full_name;
    Ok(BranchInfo {
        name: name.to_owned(),
        full_name,
        oid,
        upstream,
        is_head,
    })
}

fn upstream_info(repository: &Repository, full_name: &str, local: Oid) -> Option<UpstreamInfo> {
    let upstream_name = repository.branch_upstream_name(full_name).ok()?;
    let upstream_name = lossy(&upstream_name);
    let remote = repository.branch_upstream_remote(full_name).ok()?;
    let remote = lossy(&remote);
    let oid = repository.find_reference(&upstream_name).ok()?.target()?;
    let branch = upstream_name
        .strip_prefix(&format!("refs/remotes/{remote}/"))
        .unwrap_or(&upstream_name)
        .to_string();
    let (ahead, behind) = repository.graph_ahead_behind(local, oid).unwrap_or((0, 0));
    Some(UpstreamInfo {
        remote,
        branch,
        oid,
        ahead,
        behind,
    })
}

fn split_remote_branch(rest: &str, remote_names: &[&str]) -> (String, String) {
    for remote in remote_names {
        if let Some(name) = rest
            .strip_prefix(remote)
            .and_then(|tail| tail.strip_prefix('/'))
        {
            return (remote.to_string(), name.to_string());
        }
    }
    match rest.split_once('/') {
        Some((remote, name)) => (remote.to_string(), name.to_string()),
        None => (String::new(), rest.to_string()),
    }
}

fn load_remotes(repository: &Repository) -> Result<Vec<RemoteInfo>, GitError> {
    let mut remotes = Vec::new();
    for name in repository.remotes()?.iter_bytes() {
        let name = lossy(name);
        let url = match repository.find_remote(&name) {
            Ok(remote) => lossy(remote.url_bytes()),
            Err(error) => {
                tracing::warn!("couldn't read remote {name}: {error}");
                String::new()
            }
        };
        remotes.push(RemoteInfo { name, url });
    }
    Ok(remotes)
}
