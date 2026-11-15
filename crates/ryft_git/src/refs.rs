use std::{
    collections::HashMap,
    hash::{DefaultHasher, Hash, Hasher},
    path::Path,
};

use git2::{ErrorCode, Oid, ReferenceType, Repository, RepositoryState};

use crate::{GitError, Identity, identity_from_config, status::lossy};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepoSnapshot {
    pub head: HeadState,
    pub head_is_published: bool,
    pub local_branches: Vec<BranchInfo>,
    pub remote_branches: Vec<RemoteBranchInfo>,
    pub remotes: Vec<RemoteInfo>,
    pub tags: Vec<TagInfo>,
    pub stashes: Vec<StashInfo>,
    pub state: SequenceState,
    pub identity: Option<Identity>,
    pub labels_by_oid: HashMap<Oid, Vec<RefLabel>>,
    pub refs_fingerprint: u64,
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
    for reference in repository.references()? {
        let reference = reference?;
        let full_name = lossy(reference.name_bytes());
        if reference.kind() == Some(ReferenceType::Symbolic) {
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

    Ok(RepoSnapshot {
        head,
        head_is_published,
        local_branches,
        remote_branches,
        remotes,
        tags,
        stashes,
        state,
        identity,
        labels_by_oid,
        refs_fingerprint: fingerprint.finish(),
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
