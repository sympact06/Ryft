use std::{
    collections::HashMap,
    io,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};

use git2::{Delta, DiffFindOptions, Oid, Repository, Sort};
use smallvec::SmallVec;

use crate::{
    GitError,
    diff::{AI_EVIDENCE_BYTES, AiPatches, ai_patches},
    operations::{RebaseAction, RebaseEntry},
    signing::{SignatureFormat, signature_format},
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
    /// The commit carries a `gpgsig` or `gpgsig-sha256` header.
    pub signed: bool,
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
    /// `None` when the commit isn't signed.
    pub signature_format: Option<SignatureFormat>,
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
        signed: commit.header_field_bytes("gpgsig").is_ok()
            || commit.header_field_bytes("gpgsig-sha256").is_ok(),
    }
}

/// What a comparison of two commits starts from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CompareMode {
    /// The base commit itself, like `git diff base target`.
    #[default]
    Direct,
    /// The best common ancestor of both commits, like `git diff base...target`:
    /// only what the target added since the two diverged.
    MergeBase,
}

/// Two commits and the files that differ between them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompareDetails {
    /// The base the user chose.
    pub base: CommitSummary,
    pub target: CommitSummary,
    /// The common ancestor the changes start from when comparing from the
    /// merge base.
    pub merge_base: Option<CommitSummary>,
    pub files: Vec<ChangedFile>,
}

impl CompareDetails {
    /// The commit whose tree the changes start from.
    pub fn from(&self) -> &CommitSummary {
        self.merge_base.as_ref().unwrap_or(&self.base)
    }
}

/// The changes from `base`'s tree to `target`'s, like `git diff base target`,
/// or with [`CompareMode::MergeBase`] from their merge base's tree.
pub fn load_compare(
    workdir: &Path,
    base: Oid,
    target: Oid,
    mode: CompareMode,
) -> Result<CompareDetails, GitError> {
    let repository = Repository::open(workdir)?;
    let base_commit = repository.find_commit(base)?;
    let target_commit = repository.find_commit(target)?;
    let merge_base = match mode {
        CompareMode::Direct => None,
        CompareMode::MergeBase => match repository.merge_base(base, target) {
            Ok(oid) => Some(repository.find_commit(oid)?),
            Err(error) if error.code() == git2::ErrorCode::NotFound => {
                return Err(GitError::Invalid(
                    "No common ancestor found in this repository.".to_string(),
                ));
            }
            Err(error) => return Err(error.into()),
        },
    };
    let from = merge_base.as_ref().unwrap_or(&base_commit);
    let mut diff =
        repository.diff_tree_to_tree(Some(&from.tree()?), Some(&target_commit.tree()?), None)?;
    diff.find_similar(Some(DiffFindOptions::new().renames(true)))?;
    Ok(CompareDetails {
        base: summarize(&base_commit),
        target: summarize(&target_commit),
        merge_base: merge_base.as_ref().map(summarize),
        files: changed_files(&diff)?,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PrAiTips {
    pub base: Oid,
    pub head: Oid,
}

pub fn pr_ai_tips(
    workdir: &Path,
    remote: &str,
    base: &str,
    source: &str,
) -> Result<PrAiTips, GitError> {
    let repository = Repository::open(workdir)?;
    let base = repository
        .refname_to_id(&format!("refs/remotes/{remote}/{base}"))
        .map_err(|error| {
            if error.code() == git2::ErrorCode::NotFound {
                GitError::Invalid("Fetch the base branch first.".into())
            } else {
                error.into()
            }
        })?;
    let head = repository.refname_to_id(&format!("refs/heads/{source}"))?;
    Ok(PrAiTips { base, head })
}

pub struct PrAiEvidence {
    pub changes: AiPatches,
    pub subjects: Vec<String>,
    pub subjects_truncated: bool,
}

pub fn pr_ai_evidence(workdir: &Path, base: Oid, head: Oid) -> Result<PrAiEvidence, GitError> {
    const MAX_SUBJECTS: usize = 20;
    const SUBJECT_BUDGET: usize = 4096;
    let repository = Repository::open(workdir)?;
    let from = repository.merge_base(base, head).map_err(|error| {
        if error.code() == git2::ErrorCode::NotFound {
            GitError::Invalid("No common ancestor found in this repository.".into())
        } else {
            error.into()
        }
    })?;
    let start = repository.find_commit(from)?.tree()?;
    let end = repository.find_commit(head)?.tree()?;
    let mut diff = repository.diff_tree_to_tree(Some(&start), Some(&end), None)?;
    diff.find_similar(Some(DiffFindOptions::new().renames(true)))?;
    let changes = ai_patches(&repository, &diff, AI_EVIDENCE_BYTES - SUBJECT_BUDGET)?;
    let mut walk = repository.revwalk()?;
    walk.set_sorting(Sort::TIME)?;
    walk.push(head)?;
    walk.hide(base)?;
    let mut subjects = Vec::new();
    let mut subjects_truncated = false;
    let mut remaining = SUBJECT_BUDGET - 128;
    for (index, oid) in walk.enumerate() {
        if index == MAX_SUBJECTS {
            subjects_truncated = true;
            break;
        }
        let commit = repository.find_commit(oid?)?;
        let Some(subject) = commit
            .summary()
            .ok()
            .flatten()
            .filter(|subject| !subject.chars().any(char::is_control))
        else {
            subjects_truncated = true;
            continue;
        };
        if subject.len() + 3 > remaining {
            subjects_truncated = true;
            break;
        }
        remaining -= subject.len() + 3;
        subjects.push(subject.to_owned());
    }
    Ok(PrAiEvidence {
        changes,
        subjects,
        subjects_truncated,
    })
}

/// One move of HEAD, `HEAD@{index}`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeadReflogEntry {
    /// The entry's place in the log, newest first: `n` of `HEAD@{n}`.
    pub index: usize,
    /// The commit HEAD moved to.
    pub oid: Oid,
    pub time: i64,
    pub message: String,
}

/// The HEAD reflog of the worktree at `workdir`, newest first; empty when
/// there is none. Reads only the log, not the commits it names, which may
/// no longer be in any branch's history.
pub fn head_reflog(workdir: &Path) -> Result<Vec<HeadReflogEntry>, GitError> {
    let repository = Repository::open(workdir)?;
    let reflog = match repository.reflog("HEAD") {
        Ok(reflog) => reflog,
        Err(error) if error.code() == git2::ErrorCode::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    Ok(reflog
        .iter()
        .enumerate()
        .map(|(index, entry)| HeadReflogEntry {
            index,
            oid: entry.id_new(),
            time: entry.committer().when().seconds(),
            message: entry.message_bytes().map(lossy).unwrap_or_default(),
        })
        .collect())
}

/// How many commits [`force_push_preview`] lists; one more is read to tell
/// that there are others.
pub const FORCE_PUSH_PREVIEW_COMMITS: usize = 10;

/// The commits reachable from `upstream` but not from `local`, newest first:
/// what pushing `local` over `upstream` takes off the remote branch. Reads
/// at most [`FORCE_PUSH_PREVIEW_COMMITS`] plus one, which only tells that
/// there are more. Empty when a normal push would do.
pub fn force_push_preview(
    workdir: &Path,
    local: Oid,
    upstream: Oid,
) -> Result<Vec<CommitSummary>, GitError> {
    let repository = Repository::open(workdir)?;
    let mut walk = repository.revwalk()?;
    walk.set_sorting(Sort::TOPOLOGICAL | Sort::TIME)?;
    walk.push(upstream)?;
    walk.hide(local)?;
    walk.take(FORCE_PUSH_PREVIEW_COMMITS + 1)
        .map(|oid| Ok(summarize(&repository.find_commit(oid?)?)))
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileHistoryEntry {
    pub commit: CommitSummary,
    /// The file's path in this commit, which is an older name for commits
    /// before a rename.
    pub path: String,
}

/// Commits reachable from HEAD that changed `path`, newest first, following
/// the file back through renames. A merge is listed only when the file
/// differs from every parent, like `git log`'s default history simplification.
pub fn file_history(
    workdir: &Path,
    path: &str,
    limit: usize,
) -> Result<Vec<FileHistoryEntry>, GitError> {
    let repository = Repository::open(workdir)?;
    let Ok(head) = repository.head().and_then(|head| head.peel_to_commit()) else {
        return Ok(Vec::new());
    };
    let entry_at = |commit: &git2::Commit<'_>, file: &str| -> Result<Option<Oid>, GitError> {
        Ok(commit
            .tree()?
            .get_path(Path::new(file))
            .ok()
            .map(|entry| entry.id()))
    };
    let mut file = path.to_string();
    let mut walk = repository.revwalk()?;
    walk.set_sorting(Sort::TOPOLOGICAL | Sort::TIME)?;
    walk.push(head.id())?;
    let mut entries = Vec::new();
    for oid in walk {
        let commit = repository.find_commit(oid?)?;
        let entry = entry_at(&commit, &file)?;
        let changed = if commit.parent_count() == 0 {
            entry.is_some()
        } else {
            let mut differs_from_all = true;
            for parent in commit.parents() {
                if entry_at(&parent, &file)? == entry {
                    differs_from_all = false;
                    break;
                }
            }
            differs_from_all
        };
        if !changed {
            continue;
        }
        entries.push(FileHistoryEntry {
            commit: summarize(&commit),
            path: file.clone(),
        });
        if entries.len() == limit {
            break;
        }
        if entry.is_some()
            && commit.parent_count() > 0
            && entry_at(&commit.parent(0)?, &file)?.is_none()
            && let Some(old_path) = renamed_from(&repository, &commit, &file)?
        {
            file = old_path;
        }
    }
    Ok(entries)
}

/// The path `file` had before `commit` renamed it from its first parent.
fn renamed_from(
    repository: &Repository,
    commit: &git2::Commit<'_>,
    file: &str,
) -> Result<Option<String>, GitError> {
    let parent_tree = commit.parent(0)?.tree()?;
    let mut diff = repository.diff_tree_to_tree(Some(&parent_tree), Some(&commit.tree()?), None)?;
    diff.find_similar(Some(DiffFindOptions::new().renames(true)))?;
    Ok(diff
        .deltas()
        .find(|delta| {
            delta.status() == Delta::Renamed
                && delta.new_file().path_bytes() == Some(file.as_bytes())
        })
        .and_then(|delta| delta.old_file().path_bytes().map(lossy)))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlameLine {
    /// Zero for a line that isn't committed yet.
    pub oid: Oid,
    pub author_name: String,
    pub author_time: i64,
    pub summary: String,
    pub text: String,
    /// The first line of a run of lines from the same commit.
    pub starts_block: bool,
}

/// Like git, treats a NUL in the first 8000 bytes as a sign of binary content.
fn looks_binary(bytes: &[u8]) -> bool {
    bytes.iter().take(8000).any(|byte| *byte == 0)
}

fn contains_crlf(bytes: &[u8]) -> bool {
    bytes.windows(2).any(|pair| pair == b"\r\n")
}

fn crlf_to_lf(bytes: &[u8]) -> Vec<u8> {
    bytes
        .iter()
        .enumerate()
        .filter(|(ix, byte)| !(**byte == b'\r' && bytes.get(ix + 1) == Some(&b'\n')))
        .map(|(_, byte)| *byte)
        .collect()
}

/// Blames the working-tree version of `path`. Lines that aren't committed
/// yet have a zero oid; a file deleted from the working tree is blamed as
/// committed in HEAD.
pub fn blame_file(workdir: &Path, path: &str) -> Result<Vec<BlameLine>, GitError> {
    let repository = Repository::open(workdir)?;
    let file = Path::new(path);
    let blob = match repository.head().and_then(|head| head.peel_to_tree()) {
        Ok(tree) => match tree.get_path(file) {
            Ok(entry) => Some(entry.to_object(&repository)?.peel_to_blob()?),
            Err(_) => None,
        },
        Err(_) => None,
    };
    let working = match std::fs::read(workdir.join(file)) {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    let binary = || GitError::Invalid(format!("{path} is a binary file"));
    let mut summaries: HashMap<Oid, CommitSummary> = HashMap::new();
    let (text, owners) = match (blob, working) {
        (None, None) => {
            return Err(GitError::Invalid(format!(
                "{path} isn't in HEAD or the working tree"
            )));
        }
        (Some(blob), None) => {
            if blob.is_binary() {
                return Err(binary());
            }
            let text = lossy(blob.content());
            let blame = repository.blame_file(file, None)?;
            let owners = blame_owners(&repository, &blame, text.lines().count(), &mut summaries)?;
            (text, owners)
        }
        (None, Some(bytes)) => {
            if looks_binary(&bytes) {
                return Err(binary());
            }
            let text = lossy(&bytes);
            let owners = vec![None; text.lines().count()];
            (text, owners)
        }
        (Some(blob), Some(mut bytes)) => {
            if blob.is_binary() || looks_binary(&bytes) {
                return Err(binary());
            }
            // With `core.autocrlf` the working file has CRLF line endings that
            // the committed blob doesn't; every line would look changed.
            if !contains_crlf(blob.content()) && contains_crlf(&bytes) {
                bytes = crlf_to_lf(&bytes);
            }
            let committed = repository.blame_file(file, None)?;
            let blame = committed.blame_buffer(&bytes)?;
            let text = lossy(&bytes);
            let owners = blame_owners(&repository, &blame, text.lines().count(), &mut summaries)?;
            (text, owners)
        }
    };
    let mut previous = None;
    Ok(text
        .lines()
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

/// The commit of each of the `lines` lines, `None` where it isn't committed.
fn blame_owners(
    repository: &Repository,
    blame: &git2::Blame<'_>,
    lines: usize,
    summaries: &mut HashMap<Oid, CommitSummary>,
) -> Result<Vec<Option<Oid>>, GitError> {
    let mut owners: Vec<Option<Oid>> = vec![None; lines];
    for hunk in blame.iter() {
        let oid = hunk.final_commit_id();
        if oid.is_zero() {
            continue;
        }
        let start = hunk.final_start_line().saturating_sub(1);
        for owner in owners.iter_mut().skip(start).take(hunk.lines_in_hunk()) {
            *owner = Some(oid);
        }
        if let std::collections::hash_map::Entry::Vacant(entry) = summaries.entry(oid) {
            entry.insert(summarize(&repository.find_commit(oid)?));
        }
    }
    Ok(owners)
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

/// The commits an edit of one commit rewrites: everything after `base` up to
/// HEAD, oldest first.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EditRange {
    pub base: Oid,
    pub commits: Vec<RangeCommit>,
}

/// Why a commit can't be reworded, squashed, fixed up or dropped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditRefusal {
    RootCommit,
    ParentIsRoot,
    MergeCommit,
    NotOnCurrentBranch,
    MergeInRange,
}

impl EditRefusal {
    pub fn message(self) -> &'static str {
        match self {
            EditRefusal::RootCommit => {
                "The first commit of the repository can't be changed this way."
            }
            EditRefusal::ParentIsRoot => {
                "A commit can't be folded into the first commit of the repository this way."
            }
            EditRefusal::MergeCommit => "Merge commits can't be changed this way.",
            EditRefusal::NotOnCurrentBranch => "Choose a commit of the current branch.",
            EditRefusal::MergeInRange => {
                "The commits after this one include a merge, which interactive rebase can't keep."
            }
        }
    }
}

/// The rebase range for editing `target`. With `fold_into_parent` (squash and
/// fixup) the range also includes `target`'s parent, which it is folded into.
pub fn load_edit_range(
    workdir: &Path,
    target: Oid,
    fold_into_parent: bool,
) -> Result<Result<EditRange, EditRefusal>, GitError> {
    let repository = Repository::open(workdir)?;
    let commit = repository.find_commit(target)?;
    match commit.parent_count() {
        0 => return Ok(Err(EditRefusal::RootCommit)),
        1 => {}
        _ => return Ok(Err(EditRefusal::MergeCommit)),
    }
    let parent = commit.parent(0)?;
    let base = if fold_into_parent {
        match parent.parent_count() {
            0 => return Ok(Err(EditRefusal::ParentIsRoot)),
            1 => parent.parent_id(0)?,
            _ => return Ok(Err(EditRefusal::MergeCommit)),
        }
    } else {
        parent.id()
    };
    let Some(commits) = load_rebase_range(workdir, base)? else {
        return Ok(Err(EditRefusal::NotOnCurrentBranch));
    };
    if !commits.iter().any(|commit| commit.oid == target) {
        return Ok(Err(EditRefusal::NotOnCurrentBranch));
    }
    if commits.iter().any(|commit| commit.parent_count > 1) {
        return Ok(Err(EditRefusal::MergeInRange));
    }
    Ok(Ok(EditRange { base, commits }))
}

/// The rebase range for squashing or reordering `targets`, commits of the
/// current branch: everything after the parent of the oldest of them, and
/// with `older` up to that many commits below it as well, so a reorder can
/// move the targets further down.
pub fn load_commits_range(
    workdir: &Path,
    targets: &[Oid],
    older: usize,
) -> Result<Result<EditRange, EditRefusal>, GitError> {
    let repository = Repository::open(workdir)?;
    for &target in targets {
        match repository.find_commit(target)?.parent_count() {
            0 => return Ok(Err(EditRefusal::RootCommit)),
            1 => {}
            _ => return Ok(Err(EditRefusal::MergeCommit)),
        }
    }
    let mut oldest = None;
    for &target in targets {
        let mut is_oldest = true;
        for &other in targets {
            if other != target && !repository.graph_descendant_of(other, target)? {
                is_oldest = false;
                break;
            }
        }
        if is_oldest {
            oldest = Some(target);
            break;
        }
    }
    // Targets on parallel lines of history can't all be on the current
    // branch's line, which is all a rebase rewrites.
    let Some(oldest) = oldest else {
        return Ok(Err(EditRefusal::NotOnCurrentBranch));
    };
    let mut base = repository.find_commit(oldest)?.parent(0)?;
    for _ in 0..older {
        if base.parent_count() != 1 {
            break;
        }
        base = base.parent(0)?;
    }
    let base = base.id();
    let Some(commits) = load_rebase_range(workdir, base)? else {
        return Ok(Err(EditRefusal::NotOnCurrentBranch));
    };
    if !targets
        .iter()
        .all(|target| commits.iter().any(|commit| commit.oid == *target))
    {
        return Ok(Err(EditRefusal::NotOnCurrentBranch));
    }
    if commits.iter().any(|commit| commit.parent_count > 1) {
        return Ok(Err(EditRefusal::MergeInRange));
    }
    Ok(Ok(EditRange { base, commits }))
}

/// The commits of `oids` that HEAD already contains, which a cherry-pick
/// would stop on as empty.
pub fn commits_in_head(workdir: &Path, oids: &[Oid]) -> Result<Vec<Oid>, GitError> {
    let repository = Repository::open(workdir)?;
    let Ok(head) = repository.head().and_then(|head| head.peel_to_commit()) else {
        return Ok(Vec::new());
    };
    let head = head.id();
    let mut contained = Vec::new();
    for &oid in oids {
        if oid == head || repository.graph_descendant_of(head, oid)? {
            contained.push(oid);
        }
    }
    Ok(contained)
}

/// The rebase plan that squashes `targets` into the oldest of them, which
/// takes their place in `range`: the commits between them move after the
/// squashed commit.
pub fn squash_entries(range: &EditRange, targets: &[Oid]) -> Vec<RebaseEntry> {
    let entry = |commit: &RangeCommit, action| RebaseEntry {
        action,
        oid: commit.oid,
        summary: commit.summary.clone(),
        new_message: None,
    };
    let (squashed, others): (Vec<_>, Vec<_>) = range
        .commits
        .iter()
        .partition(|commit| targets.contains(&commit.oid));
    let position = range
        .commits
        .iter()
        .position(|commit| targets.contains(&commit.oid))
        .unwrap_or(0);
    let mut entries: Vec<RebaseEntry> = others[..position]
        .iter()
        .map(|commit| entry(commit, RebaseAction::Pick))
        .collect();
    entries.extend(squashed.iter().enumerate().map(|(ix, commit)| {
        let action = if ix == 0 {
            RebaseAction::Pick
        } else {
            RebaseAction::Squash
        };
        entry(commit, action)
    }));
    entries.extend(
        others[position..]
            .iter()
            .map(|commit| entry(commit, RebaseAction::Pick)),
    );
    entries
}

/// The rebase plan that applies `action` to `target` and keeps every other
/// commit of `range`.
pub fn edit_entries(
    range: &EditRange,
    target: Oid,
    action: RebaseAction,
    new_message: Option<String>,
) -> Vec<RebaseEntry> {
    range
        .commits
        .iter()
        .map(|commit| {
            let is_target = commit.oid == target;
            RebaseEntry {
                action: if is_target {
                    action
                } else {
                    RebaseAction::Pick
                },
                oid: commit.oid,
                summary: commit.summary.clone(),
                new_message: if is_target { new_message.clone() } else { None },
            }
        })
        .collect()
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
        signature_format: signature_format(&repository, oid),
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
