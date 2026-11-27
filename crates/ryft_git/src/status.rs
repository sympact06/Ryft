use std::{collections::HashSet, path::Path};

use git2::{AttrCheckFlags, Delta, Repository, Status, StatusOptions};

use crate::GitError;

pub const MAX_FILES_WITH_LINE_STATS: usize = 2000;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WorkingTreeStatus {
    pub staged: Vec<StatusEntry>,
    pub unstaged: Vec<StatusEntry>,
    pub conflicted: Vec<StatusEntry>,
}

impl WorkingTreeStatus {
    pub fn is_clean(&self) -> bool {
        self.staged.is_empty() && self.unstaged.is_empty() && self.conflicted.is_empty()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusEntry {
    pub path: String,
    pub old_path: Option<String>,
    pub kind: ChangeKind,
    pub lfs: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ChangeKind {
    Added,
    Modified,
    Deleted,
    Renamed,
    Typechange,
    Untracked,
    Conflicted,
}

impl ChangeKind {
    pub fn letter(self) -> &'static str {
        match self {
            ChangeKind::Added => "A",
            ChangeKind::Modified => "M",
            ChangeKind::Deleted => "D",
            ChangeKind::Renamed => "R",
            ChangeKind::Typechange => "T",
            ChangeKind::Untracked => "?",
            ChangeKind::Conflicted => "C",
        }
    }

    pub(crate) fn from_delta(delta: Delta) -> ChangeKind {
        match delta {
            Delta::Added | Delta::Copied => ChangeKind::Added,
            Delta::Deleted => ChangeKind::Deleted,
            Delta::Renamed => ChangeKind::Renamed,
            Delta::Typechange => ChangeKind::Typechange,
            Delta::Untracked => ChangeKind::Untracked,
            Delta::Conflicted => ChangeKind::Conflicted,
            _ => ChangeKind::Modified,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChangedFile {
    pub path: String,
    pub old_path: Option<String>,
    pub kind: ChangeKind,
    pub additions: usize,
    pub deletions: usize,
    pub binary: bool,
}

pub fn load_status(workdir: &Path) -> Result<WorkingTreeStatus, GitError> {
    let repository = Repository::open(workdir)?;
    let mut options = StatusOptions::new();
    options
        .include_untracked(true)
        .recurse_untracked_dirs(true)
        .include_ignored(false)
        .renames_head_to_index(true)
        .renames_index_to_workdir(true);
    let statuses = repository.statuses(Some(&mut options))?;
    // Edits inside a submodule can't be staged from the parent, so a
    // submodule still at its recorded commit has no unstaged entry.
    let unchanged_submodules: HashSet<String> = repository
        .submodules()?
        .iter()
        .filter(|submodule| {
            submodule.index_id().is_some() && submodule.index_id() == submodule.workdir_id()
        })
        .map(|submodule| submodule.path().to_string_lossy().into_owned())
        .collect();
    let mut status = WorkingTreeStatus::default();
    for entry in statuses.iter() {
        let flags = entry.status();
        let path = lossy(entry.path_bytes());
        if flags.contains(Status::CONFLICTED) {
            status.conflicted.push(StatusEntry {
                lfs: is_lfs(&repository, &path),
                path,
                old_path: None,
                kind: ChangeKind::Conflicted,
            });
            continue;
        }
        let staged_kind = if flags.contains(Status::INDEX_NEW) {
            Some(ChangeKind::Added)
        } else if flags.contains(Status::INDEX_DELETED) {
            Some(ChangeKind::Deleted)
        } else if flags.contains(Status::INDEX_RENAMED) {
            Some(ChangeKind::Renamed)
        } else if flags.contains(Status::INDEX_TYPECHANGE) {
            Some(ChangeKind::Typechange)
        } else if flags.contains(Status::INDEX_MODIFIED) {
            Some(ChangeKind::Modified)
        } else {
            None
        };
        if let Some(kind) = staged_kind {
            let (new_path, old_path) = entry
                .head_to_index()
                .map(|delta| delta_paths(&delta))
                .unwrap_or_else(|| (path.clone(), None));
            status.staged.push(StatusEntry {
                lfs: is_lfs(&repository, &new_path),
                path: new_path,
                old_path: old_path.filter(|_| kind == ChangeKind::Renamed),
                kind,
            });
        }
        let unstaged_kind = if flags.contains(Status::WT_NEW) {
            Some(ChangeKind::Untracked)
        } else if flags.contains(Status::WT_DELETED) {
            Some(ChangeKind::Deleted)
        } else if flags.contains(Status::WT_RENAMED) {
            Some(ChangeKind::Renamed)
        } else if flags.contains(Status::WT_TYPECHANGE) {
            Some(ChangeKind::Typechange)
        } else if flags.contains(Status::WT_MODIFIED) {
            Some(ChangeKind::Modified)
        } else {
            None
        };
        if let Some(kind) = unstaged_kind
            && !unchanged_submodules.contains(&path)
        {
            let (new_path, old_path) = entry
                .index_to_workdir()
                .map(|delta| delta_paths(&delta))
                .unwrap_or_else(|| (path.clone(), None));
            status.unstaged.push(StatusEntry {
                lfs: is_lfs(&repository, &new_path),
                path: new_path,
                old_path: old_path.filter(|_| kind == ChangeKind::Renamed),
                kind,
            });
        }
    }
    for entries in [
        &mut status.staged,
        &mut status.unstaged,
        &mut status.conflicted,
    ] {
        entries.sort_by(|left, right| left.path.cmp(&right.path));
    }
    Ok(status)
}

pub(crate) fn is_lfs(repository: &Repository, path: &str) -> bool {
    matches!(
        repository.get_attr(Path::new(path), "filter", AttrCheckFlags::FILE_THEN_INDEX),
        Ok(Some("lfs"))
    )
}

/// The new and old paths of `delta`, decoded lossily. A path that isn't
/// valid UTF-8 can't round-trip through these strings, so the patch readers
/// in `diff.rs` refuse it rather than stage parts of the wrong file.
fn delta_paths(delta: &git2::DiffDelta<'_>) -> (String, Option<String>) {
    let new_path = delta.new_file().path_bytes().map(lossy);
    let old_path = delta.old_file().path_bytes().map(lossy);
    match new_path {
        Some(new_path) => {
            let old_path = old_path.filter(|old_path| *old_path != new_path);
            (new_path, old_path)
        }
        None => (old_path.unwrap_or_default(), None),
    }
}

/// Collects changed files from a diff, with line counts unless the diff is huge.
pub(crate) fn changed_files(diff: &git2::Diff<'_>) -> Result<Vec<ChangedFile>, GitError> {
    let count = diff.deltas().len();
    let with_stats = count <= MAX_FILES_WITH_LINE_STATS;
    let mut files = Vec::with_capacity(count);
    for (ix, delta) in diff.deltas().enumerate() {
        let (path, old_path) = delta_paths(&delta);
        let kind = ChangeKind::from_delta(delta.status());
        let mut binary = delta.flags().is_binary();
        let (mut additions, mut deletions) = (0, 0);
        if with_stats {
            match git2::Patch::from_diff(diff, ix)? {
                Some(patch) => {
                    let (_, added, deleted) = patch.line_stats()?;
                    additions = added;
                    deletions = deleted;
                    binary = patch.delta().flags().is_binary();
                }
                None => binary = true,
            }
        }
        files.push(ChangedFile {
            path,
            old_path: old_path.filter(|_| kind == ChangeKind::Renamed),
            kind,
            additions,
            deletions,
            binary,
        });
    }
    Ok(files)
}

pub(crate) fn lossy(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}
