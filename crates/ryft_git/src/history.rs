use std::{
    collections::HashMap,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};

use git2::{DiffFindOptions, Oid, Repository, Sort};
use smallvec::SmallVec;

use crate::{
    GitError,
    status::{ChangedFile, changed_files, lossy},
};

#[derive(Clone, Debug, Default)]
pub struct Topology {
    pub oids: Vec<Oid>,
    pub parents: Vec<SmallVec<[u32; 2]>>,
    pub row_by_oid: HashMap<Oid, u32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitSummary {
    pub oid: Oid,
    pub summary: String,
    pub author_name: String,
    pub author_email: String,
    pub author_time: i64,
    pub author_offset_minutes: i32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitDetails {
    pub oid: Oid,
    pub summary: String,
    pub body: String,
    pub author: Signature,
    pub committer: Signature,
    pub parents: Vec<Oid>,
    pub files: Vec<ChangedFile>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Signature {
    pub name: String,
    pub email: String,
    pub time: i64,
    pub offset_minutes: i32,
}

impl Signature {
    fn from_git(signature: &git2::Signature<'_>) -> Signature {
        let when = signature.when();
        Signature {
            name: lossy(signature.name_bytes()),
            email: lossy(signature.email_bytes()),
            time: when.seconds(),
            offset_minutes: when.offset_minutes(),
        }
    }
}

pub fn load_topology(workdir: &Path, include_remotes: bool) -> Result<Topology, GitError> {
    let repository = Repository::open(workdir)?;
    let mut walk = repository.revwalk()?;
    walk.set_sorting(Sort::TOPOLOGICAL | Sort::TIME)?;
    walk.push_glob("refs/heads")?;
    walk.push_glob("refs/tags")?;
    if include_remotes {
        walk.push_glob("refs/remotes")?;
    }
    if repository
        .head()
        .ok()
        .and_then(|head| head.target())
        .is_some()
    {
        walk.push_head()?;
    }
    let oids = walk.collect::<Result<Vec<Oid>, _>>()?;
    let row_by_oid: HashMap<Oid, u32> = oids
        .iter()
        .enumerate()
        .map(|(row, oid)| (*oid, row as u32))
        .collect();
    let mut parents = Vec::with_capacity(oids.len());
    for oid in &oids {
        let commit = repository.find_commit(*oid)?;
        parents.push(
            commit
                .parent_ids()
                .filter_map(|parent| row_by_oid.get(&parent).copied())
                .collect(),
        );
    }
    Ok(Topology {
        oids,
        parents,
        row_by_oid,
    })
}

pub fn load_commit_summaries(workdir: &Path, oids: &[Oid]) -> Result<Vec<CommitSummary>, GitError> {
    let repository = Repository::open(workdir)?;
    oids.iter()
        .map(|oid| Ok(summarize(&repository.find_commit(*oid)?)))
        .collect()
}

fn summarize(commit: &git2::Commit<'_>) -> CommitSummary {
    let author = commit.author();
    let when = author.when();
    CommitSummary {
        oid: commit.id(),
        summary: commit.summary_bytes().map(lossy).unwrap_or_default(),
        author_name: lossy(author.name_bytes()),
        author_email: lossy(author.email_bytes()),
        author_time: when.seconds(),
        author_offset_minutes: when.offset_minutes(),
    }
}

/// Commits reachable from HEAD that changed `path`, newest first. A merge is
/// listed only when the file differs from every parent, like `git log`'s
/// default history simplification.
pub fn file_history(
    workdir: &Path,
    path: &str,
    limit: usize,
) -> Result<Vec<CommitSummary>, GitError> {
    let repository = Repository::open(workdir)?;
    let Ok(head) = repository.head().and_then(|head| head.peel_to_commit()) else {
        return Ok(Vec::new());
    };
    let file = Path::new(path);
    let entry_at = |commit: &git2::Commit<'_>| -> Result<Option<Oid>, GitError> {
        Ok(commit.tree()?.get_path(file).ok().map(|entry| entry.id()))
    };
    let mut walk = repository.revwalk()?;
    walk.set_sorting(Sort::TOPOLOGICAL | Sort::TIME)?;
    walk.push(head.id())?;
    let mut commits = Vec::new();
    for oid in walk {
        let commit = repository.find_commit(oid?)?;
        let entry = entry_at(&commit)?;
        let changed = if commit.parent_count() == 0 {
            entry.is_some()
        } else {
            let mut differs_from_all = true;
            for parent in commit.parents() {
                if entry_at(&parent)? == entry {
                    differs_from_all = false;
                    break;
                }
            }
            differs_from_all
        };
        if changed {
            commits.push(summarize(&commit));
            if commits.len() == limit {
                break;
            }
        }
    }
    Ok(commits)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlameLine {
    pub oid: Oid,
    pub author_name: String,
    pub author_time: i64,
    pub summary: String,
    pub text: String,
    /// The first line of a run of lines from the same commit.
    pub starts_block: bool,
}

/// Blames the committed (HEAD) version of `path`.
pub fn blame_file(workdir: &Path, path: &str) -> Result<Vec<BlameLine>, GitError> {
    let repository = Repository::open(workdir)?;
    let file = Path::new(path);
    let blob = repository
        .head()?
        .peel_to_tree()?
        .get_path(file)?
        .to_object(&repository)?
        .peel_to_blob()?;
    if blob.is_binary() {
        return Err(GitError::Invalid(format!("{path} is a binary file")));
    }
    let text = lossy(blob.content());
    let lines: Vec<&str> = text.lines().collect();
    let blame = repository.blame_file(file, None)?;
    let mut summaries: HashMap<Oid, CommitSummary> = HashMap::new();
    let mut owners: Vec<Option<Oid>> = vec![None; lines.len()];
    for hunk in blame.iter() {
        let oid = hunk.final_commit_id();
        let start = hunk.final_start_line().saturating_sub(1);
        for owner in owners.iter_mut().skip(start).take(hunk.lines_in_hunk()) {
            *owner = Some(oid);
        }
        if let std::collections::hash_map::Entry::Vacant(entry) = summaries.entry(oid) {
            entry.insert(summarize(&repository.find_commit(oid)?));
        }
    }
    let mut previous = None;
    Ok(lines
        .iter()
        .zip(owners)
        .map(|(line, owner)| {
            let oid = owner.unwrap_or(Oid::ZERO_SHA1);
            let summary = summaries.get(&oid);
            let starts_block = previous != Some(oid);
            previous = Some(oid);
            BlameLine {
                oid,
                author_name: summary
                    .map(|summary| summary.author_name.clone())
                    .unwrap_or_default(),
                author_time: summary.map_or(0, |summary| summary.author_time),
                summary: summary
                    .map(|summary| summary.summary.clone())
                    .unwrap_or_default(),
                text: line.to_string(),
                starts_block,
            }
        })
        .collect())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RangeCommit {
    pub oid: Oid,
    pub summary: String,
    pub message: String,
    pub parent_count: usize,
}

/// The commits after `base` up to HEAD, oldest first, or `None` when `base`
/// isn't a proper ancestor of HEAD.
pub fn load_rebase_range(workdir: &Path, base: Oid) -> Result<Option<Vec<RangeCommit>>, GitError> {
    let repository = Repository::open(workdir)?;
    let head = repository.head()?.peel_to_commit()?.id();
    if head == base || !repository.graph_descendant_of(head, base)? {
        return Ok(None);
    }
    let mut walk = repository.revwalk()?;
    walk.set_sorting(Sort::TOPOLOGICAL | Sort::REVERSE)?;
    walk.push(head)?;
    walk.hide(base)?;
    let commits = walk
        .map(|oid| {
            let commit = repository.find_commit(oid?)?;
            Ok(RangeCommit {
                oid: commit.id(),
                summary: commit.summary_bytes().map(lossy).unwrap_or_default(),
                message: lossy(commit.message_bytes()),
                parent_count: commit.parent_count(),
            })
        })
        .collect::<Result<Vec<_>, GitError>>()?;
    Ok(Some(commits))
}

pub fn parent_count(workdir: &Path, oid: Oid) -> Result<usize, GitError> {
    Ok(Repository::open(workdir)?.find_commit(oid)?.parent_count())
}

pub fn load_commit_details(workdir: &Path, oid: Oid) -> Result<CommitDetails, GitError> {
    let repository = Repository::open(workdir)?;
    let commit = repository.find_commit(oid)?;
    let tree = commit.tree()?;
    let parent_tree = match commit.parent(0) {
        Ok(parent) => Some(parent.tree()?),
        Err(_) => None,
    };
    let mut diff = repository.diff_tree_to_tree(parent_tree.as_ref(), Some(&tree), None)?;
    diff.find_similar(Some(DiffFindOptions::new().renames(true)))?;
    Ok(CommitDetails {
        oid,
        summary: commit.summary_bytes().map(lossy).unwrap_or_default(),
        body: commit
            .body_bytes()
            .map(lossy)
            .unwrap_or_default()
            .trim_end()
            .to_string(),
        author: Signature::from_git(&commit.author()),
        committer: Signature::from_git(&commit.committer()),
        parents: commit.parent_ids().collect(),
        files: changed_files(&diff)?,
    })
}

pub fn search_commits(
    workdir: &Path,
    topology: &Topology,
    query: &str,
    cancel: &AtomicBool,
    limit: usize,
) -> Result<Vec<u32>, GitError> {
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return Ok(Vec::new());
    }
    let is_hex = needle.len() >= 4
        && needle
            .chars()
            .all(|character| character.is_ascii_hexdigit());
    let repository = Repository::open(workdir)?;
    let mut rows = Vec::new();
    let mut oid_text = String::with_capacity(40);
    for (row, oid) in topology.oids.iter().enumerate() {
        if row % 256 == 0 && cancel.load(Ordering::Relaxed) {
            break;
        }
        if is_hex {
            oid_text.clear();
            use std::fmt::Write as _;
            if write!(oid_text, "{oid}").is_ok() && oid_text.starts_with(&needle) {
                rows.push(row as u32);
                if rows.len() >= limit {
                    break;
                }
                continue;
            }
        }
        let commit = repository.find_commit(*oid)?;
        let author = commit.author();
        let matches = [
            commit.message_bytes(),
            author.name_bytes(),
            author.email_bytes(),
        ]
        .iter()
        .any(|bytes| {
            String::from_utf8_lossy(bytes)
                .to_lowercase()
                .contains(&needle)
        });
        if matches {
            rows.push(row as u32);
            if rows.len() >= limit {
                break;
            }
        }
    }
    Ok(rows)
}
