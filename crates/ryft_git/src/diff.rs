use std::path::Path;

use git2::{Delta, DiffFindOptions, DiffOptions, Oid, Repository};

use crate::{GitError, status::lossy};

pub const MAX_PATCH_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FilePatch {
    Text(String),
    TooLarge { bytes: usize },
}

pub fn commit_file_patch(
    workdir: &Path,
    oid: Oid,
    path: &str,
    force: bool,
) -> Result<FilePatch, GitError> {
    let repository = Repository::open(workdir)?;
    let commit = repository.find_commit(oid)?;
    let tree = commit.tree()?;
    let parent_tree = match commit.parent(0) {
        Ok(parent) => Some(parent.tree()?),
        Err(_) => None,
    };
    let diff = repository.diff_tree_to_tree(
        parent_tree.as_ref(),
        Some(&tree),
        Some(&mut DiffOptions::new()),
    )?;
    render_patch(diff, path, force, false)
}

pub fn staged_file_patch(workdir: &Path, path: &str, force: bool) -> Result<FilePatch, GitError> {
    let repository = Repository::open(workdir)?;
    let head_tree = match repository.head() {
        Ok(head) => Some(head.peel_to_tree()?),
        Err(_) => None,
    };
    let index = repository.index()?;
    let diff = repository.diff_tree_to_index(
        head_tree.as_ref(),
        Some(&index),
        Some(&mut DiffOptions::new()),
    )?;
    render_patch(diff, path, force, false)
}

pub fn unstaged_file_patch(workdir: &Path, path: &str, force: bool) -> Result<FilePatch, GitError> {
    let repository = Repository::open(workdir)?;
    let index = repository.index()?;
    let mut options = DiffOptions::new();
    options
        .include_untracked(true)
        .recurse_untracked_dirs(true)
        .show_untracked_content(true);
    let diff = repository.diff_index_to_workdir(Some(&index), Some(&mut options))?;
    render_patch(diff, path, force, true)
}

// The diff spans the whole tree rather than a pathspec on `path` so that rename
// detection can see both sides of a rename; only the matching file's patch is
// generated.
fn render_patch(
    mut diff: git2::Diff<'_>,
    path: &str,
    force: bool,
    untracked: bool,
) -> Result<FilePatch, GitError> {
    diff.find_similar(Some(
        DiffFindOptions::new()
            .renames(true)
            .for_untracked(untracked),
    ))?;
    let matching = diff.deltas().position(|delta| {
        delta.new_file().path_bytes() == Some(path.as_bytes())
            || (delta.status() == Delta::Deleted
                && delta.old_file().path_bytes() == Some(path.as_bytes()))
    });
    let Some(ix) = matching else {
        return Ok(FilePatch::Text(String::new()));
    };
    let Some(mut patch) = git2::Patch::from_diff(&diff, ix)? else {
        let Some(delta) = diff.get_delta(ix) else {
            return Ok(FilePatch::Text(String::new()));
        };
        return Ok(FilePatch::Text(binary_header(&delta)));
    };
    let size = patch.size(true, true, true);
    if !force && size > MAX_PATCH_BYTES {
        return Ok(FilePatch::TooLarge { bytes: size });
    }
    let buffer = patch.to_buf()?;
    Ok(FilePatch::Text(lossy(&buffer)))
}

fn binary_header(delta: &git2::DiffDelta<'_>) -> String {
    let new_path = delta.new_file().path_bytes().map(lossy).unwrap_or_default();
    let old_path = delta
        .old_file()
        .path_bytes()
        .map(lossy)
        .unwrap_or_else(|| new_path.clone());
    let mut text = format!("diff --git a/{old_path} b/{new_path}\n");
    let (old_label, new_label) = match delta.status() {
        Delta::Added | Delta::Untracked => {
            text.push_str("new file mode 100644\n");
            ("/dev/null".to_string(), format!("b/{new_path}"))
        }
        Delta::Deleted => {
            text.push_str("deleted file mode 100644\n");
            (format!("a/{old_path}"), "/dev/null".to_string())
        }
        _ => (format!("a/{old_path}"), format!("b/{new_path}")),
    };
    text.push_str(&format!(
        "Binary files {old_label} and {new_label} differ\n"
    ));
    text
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PatchLine {
    /// `'+'`, `'-'` or `' '`.
    pub origin: char,
    pub old_line: Option<u32>,
    pub new_line: Option<u32>,
    text: String,
    no_newline: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PatchHunk {
    pub old_start: u32,
    pub new_start: u32,
    pub lines: Vec<PatchLine>,
}

impl PatchHunk {
    pub fn first_change(&self) -> Option<&PatchLine> {
        self.lines.iter().find(|line| line.origin != ' ')
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedPatch {
    header: Vec<String>,
    pub hunks: Vec<PatchHunk>,
}

fn hunk_start(range: &str) -> Option<u32> {
    range.split(',').next().and_then(|start| start.parse().ok())
}

/// Parses a single-file patch as produced by the `*_file_patch` functions.
pub fn parse_patch(patch: &str) -> ParsedPatch {
    let mut parsed = ParsedPatch {
        header: Vec::new(),
        hunks: Vec::new(),
    };
    let (mut old_line, mut new_line) = (0, 0);
    for line in patch.lines() {
        if let Some(rest) = line.strip_prefix("@@ -") {
            let mut ranges = rest.split_whitespace();
            let old_start = ranges.next().and_then(hunk_start).unwrap_or(0);
            let new_start = ranges
                .next()
                .and_then(|range| range.strip_prefix('+'))
                .and_then(hunk_start)
                .unwrap_or(0);
            (old_line, new_line) = (old_start, new_start);
            parsed.hunks.push(PatchHunk {
                old_start,
                new_start,
                lines: Vec::new(),
            });
            continue;
        }
        let Some(hunk) = parsed.hunks.last_mut() else {
            parsed.header.push(line.to_string());
            continue;
        };
        let (origin, text) = match line.chars().next() {
            Some(origin @ ('+' | '-' | ' ')) => (origin, &line[1..]),
            Some('\\') => {
                if let Some(previous) = hunk.lines.last_mut() {
                    previous.no_newline = true;
                }
                continue;
            }
            None => (' ', ""),
            Some(_) => continue,
        };
        let (old, new) = match origin {
            '+' => (None, Some(new_line)),
            '-' => (Some(old_line), None),
            _ => (Some(old_line), Some(new_line)),
        };
        if old.is_some() {
            old_line += 1;
        }
        if new.is_some() {
            new_line += 1;
        }
        hunk.lines.push(PatchLine {
            origin,
            old_line: old,
            new_line: new,
            text: text.to_string(),
            no_newline: false,
        });
    }
    parsed
}

/// Builds a patch containing only the selected changed lines, for
/// `git apply --recount`. With `reverse` the result is meant to be applied
/// with `-R` (unstaging or discarding), so unselected additions stay as
/// context instead of unselected deletions. Returns `None` when nothing is
/// selected, or when a partial selection can't be expressed (removing only
/// part of a created or deleted file).
pub fn partial_patch(
    patch: &ParsedPatch,
    reverse: bool,
    selected: impl Fn(usize, &PatchLine) -> bool,
) -> Option<String> {
    let creates = patch
        .header
        .iter()
        .any(|line| line.starts_with("new file mode"));
    let deletes = patch
        .header
        .iter()
        .any(|line| line.starts_with("deleted file mode"));
    let mut every_change_selected = true;
    let mut text = String::new();
    for line in &patch.header {
        text.push_str(line);
        text.push('\n');
    }
    let mut any_change = false;
    for (hunk_index, hunk) in patch.hunks.iter().enumerate() {
        let mut body = String::new();
        let mut hunk_changes = false;
        for line in &hunk.lines {
            let origin = if line.origin == ' ' {
                Some(' ')
            } else if selected(hunk_index, line) {
                hunk_changes = true;
                Some(line.origin)
            } else {
                every_change_selected = false;
                match (line.origin, reverse) {
                    ('-', false) | ('+', true) => Some(' '),
                    _ => None,
                }
            };
            if let Some(origin) = origin {
                body.push(origin);
                body.push_str(&line.text);
                body.push('\n');
                if line.no_newline {
                    body.push_str("\\ No newline at end of file\n");
                }
            }
        }
        if hunk_changes {
            any_change = true;
            text.push_str(&format!(
                "@@ -{},0 +{},0 @@\n",
                hunk.old_start, hunk.new_start
            ));
            text.push_str(&body);
        }
    }
    let partial_unsupported = (deletes || (creates && reverse)) && !every_change_selected;
    (any_change && !partial_unsupported).then_some(text)
}

#[cfg(test)]
mod tests {
    use super::{parse_patch, partial_patch};

    const PATCH: &str = "diff --git a/f.txt b/f.txt\nindex 1..2 100644\n--- a/f.txt\n+++ b/f.txt\n@@ -1,4 +1,4 @@\n one\n-two\n+TWO\n three\n four\n@@ -8,3 +8,4 @@\n eight\n nine\n+nine and a half\n ten\n";

    #[test]
    fn hunks_carry_line_numbers() {
        let parsed = parse_patch(PATCH);
        assert_eq!(parsed.hunks.len(), 2);
        let first = parsed.hunks[0].first_change().unwrap();
        assert_eq!(
            (first.origin, first.old_line, first.new_line),
            ('-', Some(2), None)
        );
        let second = parsed.hunks[1].first_change().unwrap();
        assert_eq!((second.origin, second.new_line), ('+', Some(10)));
    }

    #[test]
    fn forward_partial_keeps_unselected_deletions_as_context() {
        let parsed = parse_patch(PATCH);
        let patch = partial_patch(&parsed, false, |_, line| line.origin == '+').unwrap();
        assert!(patch.contains("@@ -1,0 +1,0 @@\n one\n two\n+TWO\n three\n four\n"));
        assert!(patch.contains("+nine and a half\n"));
        assert!(partial_patch(&parsed, false, |_, _| false).is_none());
    }

    #[test]
    fn reverse_partial_keeps_unselected_additions_as_context() {
        let parsed = parse_patch(PATCH);
        let patch = partial_patch(&parsed, true, |hunk, _| hunk == 0).unwrap();
        assert!(patch.contains("-two\n+TWO\n"));
        assert!(!patch.contains("@@ -8"));
        let only_deletion = partial_patch(&parsed, true, |_, line| line.origin == '-').unwrap();
        assert!(only_deletion.contains(" one\n-two\n TWO\n three\n"));
    }

    #[test]
    fn partial_removal_of_a_created_file_is_refused() {
        let created = "diff --git a/n.txt b/n.txt\nnew file mode 100644\n--- /dev/null\n+++ b/n.txt\n@@ -0,0 +1,2 @@\n+a\n+b\n";
        let parsed = parse_patch(created);
        assert!(partial_patch(&parsed, true, |_, line| line.new_line == Some(1)).is_none());
        assert!(partial_patch(&parsed, true, |_, _| true).is_some());
        assert!(partial_patch(&parsed, false, |_, line| line.new_line == Some(1)).is_some());
    }
}
