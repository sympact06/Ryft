use std::path::Path;

use git2::{Delta, DiffFindOptions, DiffOptions, Oid, Repository};

use crate::{GitError, status::lossy};

pub const MAX_PATCH_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PatchOptions {
    /// Renders the patch even when it is larger than `MAX_PATCH_BYTES`.
    pub force: bool,
    pub ignore_whitespace: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageKind {
    Png,
    Jpeg,
    Gif,
    Webp,
    Bmp,
    Tiff,
    Ico,
}

pub(crate) fn image_kind(path: &str) -> Option<ImageKind> {
    let extension = Path::new(path).extension()?.to_str()?.to_ascii_lowercase();
    match extension.as_str() {
        "png" => Some(ImageKind::Png),
        "jpg" | "jpeg" => Some(ImageKind::Jpeg),
        "gif" => Some(ImageKind::Gif),
        "webp" => Some(ImageKind::Webp),
        "bmp" => Some(ImageKind::Bmp),
        "tif" | "tiff" => Some(ImageKind::Tiff),
        "ico" => Some(ImageKind::Ico),
        _ => None,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FilePatch {
    /// The patch's exact bytes, as Git wrote them. Decode them only for
    /// display: partial staging rebuilds patches from these bytes, so they
    /// keep non-UTF-8 content and carriage returns.
    Text(Vec<u8>),
    TooLarge {
        bytes: usize,
    },
    /// Both sides of a changed image; a side is `None` when the file was
    /// added or deleted.
    Image {
        kind: ImageKind,
        old: Option<Vec<u8>>,
        new: Option<Vec<u8>>,
    },
}

/// What the file list a file was picked from says about renames. It decides
/// how much of the tree a patch has to diff: rename detection compares every
/// added file with every deleted one, so a whole-tree diff costs time in
/// proportion to all changes, not to the file being shown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PatchScope {
    /// The file isn't part of a rename, so only its own path is diffed.
    File,
    /// The file was renamed from this path, so only both paths are diffed.
    RenamedFrom(String),
    /// Nothing is known, so the whole tree is diffed for rename detection to
    /// see both sides of a rename.
    Tree,
}

/// The diff options for `path` in `scope`, and whether the diff needs rename
/// detection.
fn scoped_options(options: PatchOptions, path: &str, scope: &PatchScope) -> (DiffOptions, bool) {
    let mut diff_options = DiffOptions::new();
    diff_options.ignore_whitespace(options.ignore_whitespace);
    let paths = match scope {
        PatchScope::File => vec![path],
        PatchScope::RenamedFrom(old_path) => vec![old_path.as_str(), path],
        PatchScope::Tree => return (diff_options, true),
    };
    // A lossily decoded name can't match the file's real bytes. The whole
    // tree lets `render_patch` find the file and explain why it can't show it.
    if paths
        .iter()
        .any(|path| path.contains(char::REPLACEMENT_CHARACTER))
    {
        return (diff_options, true);
    }
    for path in &paths {
        diff_options.pathspec(*path);
    }
    // Literal paths, so names with `*` or `[` match only themselves.
    diff_options.disable_pathspec_match(true);
    (diff_options, paths.len() > 1)
}

pub fn commit_file_patch(
    workdir: &Path,
    oid: Oid,
    path: &str,
    scope: &PatchScope,
    options: PatchOptions,
) -> Result<FilePatch, GitError> {
    let repository = Repository::open(workdir)?;
    let commit = repository.find_commit(oid)?;
    let tree = commit.tree()?;
    let parent_tree = match commit.parent(0) {
        Ok(parent) => Some(parent.tree()?),
        Err(_) => None,
    };
    let (mut diff_options, detect_renames) = scoped_options(options, path, scope);
    let diff =
        repository.diff_tree_to_tree(parent_tree.as_ref(), Some(&tree), Some(&mut diff_options))?;
    render_patch(&repository, diff, path, options, detect_renames, None)
}

/// One file's changes from `base`'s tree to `target`'s.
pub fn compare_file_patch(
    workdir: &Path,
    base: Oid,
    target: Oid,
    path: &str,
    scope: &PatchScope,
    options: PatchOptions,
) -> Result<FilePatch, GitError> {
    let repository = Repository::open(workdir)?;
    let base_tree = repository.find_commit(base)?.tree()?;
    let target_tree = repository.find_commit(target)?.tree()?;
    let (mut diff_options, detect_renames) = scoped_options(options, path, scope);
    let diff = repository.diff_tree_to_tree(
        Some(&base_tree),
        Some(&target_tree),
        Some(&mut diff_options),
    )?;
    render_patch(&repository, diff, path, options, detect_renames, None)
}

/// What `git difftool` compares.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolSource {
    Unstaged,
    Staged,
    /// A commit against its first parent.
    Commit(Oid),
    Compare {
        base: Oid,
        target: Oid,
    },
}

/// Git's empty tree, the parent side of a root commit.
const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

/// The arguments of `git difftool` for one file of `source`.
pub fn difftool_arguments(
    workdir: &Path,
    source: ToolSource,
    path: &str,
) -> Result<Vec<String>, GitError> {
    let mut arguments = vec!["difftool".to_string(), "-y".to_string()];
    match source {
        ToolSource::Unstaged => {}
        ToolSource::Staged => arguments.push("--cached".to_string()),
        ToolSource::Commit(oid) => {
            let repository = Repository::open(workdir)?;
            let parent = match repository.find_commit(oid)?.parent_id(0) {
                Ok(parent) => parent.to_string(),
                Err(_) => EMPTY_TREE.to_string(),
            };
            arguments.extend([parent, oid.to_string()]);
        }
        ToolSource::Compare { base, target } => {
            arguments.extend([base.to_string(), target.to_string()]);
        }
    }
    arguments.extend(["--".to_string(), path.to_string()]);
    Ok(arguments)
}

pub fn staged_file_patch(
    workdir: &Path,
    path: &str,
    scope: &PatchScope,
    options: PatchOptions,
) -> Result<FilePatch, GitError> {
    let repository = Repository::open(workdir)?;
    let head_tree = match repository.head() {
        Ok(head) => Some(head.peel_to_tree()?),
        Err(_) => None,
    };
    let index = repository.index()?;
    let (mut diff_options, detect_renames) = scoped_options(options, path, scope);
    let diff =
        repository.diff_tree_to_index(head_tree.as_ref(), Some(&index), Some(&mut diff_options))?;
    render_patch(&repository, diff, path, options, detect_renames, None)
}

pub const AI_EVIDENCE_BYTES: usize = 48 * 1024;
pub(crate) const AI_EVIDENCE_LIMIT_REASON: &str = "48 KiB evidence limit";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StagedAiStamp {
    pub head: Option<Oid>,
    pub index_digest: Oid,
}

pub struct StagedAiEvidence {
    pub stamp: StagedAiStamp,
    pub changes: AiPatches,
}

pub struct AiPatches {
    pub patches: Vec<StagedAiPatch>,
    pub omitted: Vec<(String, &'static str)>,
}

pub struct StagedAiPatch {
    pub path: String,
    pub text: String,
    pub additions: usize,
    pub deletions: usize,
}

pub(crate) fn staged_ai_index(
    repository: &Repository,
) -> Result<(git2::Index, Option<git2::Commit<'_>>, StagedAiStamp), GitError> {
    let index = repository.index()?;
    if repository.state() != git2::RepositoryState::Clean || index.has_conflicts() {
        return Err(GitError::Invalid(
            "Finish the current Git operation before drafting a commit message.".into(),
        ));
    }
    let head = match repository.head() {
        Ok(reference) => Some(reference.peel_to_commit()?),
        Err(error) if error.code() == git2::ErrorCode::UnbornBranch => None,
        Err(error) => return Err(error.into()),
    };
    // libgit2 iterates the index in its canonical path/stage order. Ignore
    // stat data so reading or refreshing the worktree cannot invalidate a draft.
    let mut framed = Vec::new();
    for entry in index.iter() {
        framed.extend_from_slice(&(entry.path.len() as u64).to_be_bytes());
        framed.extend_from_slice(&entry.path);
        framed.extend_from_slice(&entry.mode.to_be_bytes());
        framed.push(((entry.flags >> 12) & 3) as u8);
        framed.push(entry.id.as_bytes().len() as u8);
        framed.extend_from_slice(entry.id.as_bytes());
    }
    let stamp = StagedAiStamp {
        head: head.as_ref().map(git2::Commit::id),
        index_digest: Oid::hash_object(git2::ObjectType::Blob, &framed)?,
    };
    Ok((index, head, stamp))
}

pub fn staged_ai_stamp(workdir: &Path) -> Result<StagedAiStamp, GitError> {
    let repository = Repository::open(workdir)?;
    staged_ai_index(&repository).map(|(_, _, stamp)| stamp)
}

pub fn staged_ai_evidence(workdir: &Path) -> Result<StagedAiEvidence, GitError> {
    let repository = Repository::open(workdir)?;
    let (index, head, stamp) = staged_ai_index(&repository)?;
    let tree = head.as_ref().map(git2::Commit::tree).transpose()?;
    let diff = repository.diff_tree_to_index(tree.as_ref(), Some(&index), None)?;
    Ok(StagedAiEvidence {
        stamp,
        changes: ai_patches(&repository, &diff, AI_EVIDENCE_BYTES)?,
    })
}

pub(crate) fn ai_patches(
    repository: &Repository,
    diff: &git2::Diff<'_>,
    mut remaining: usize,
) -> Result<AiPatches, GitError> {
    let mut evidence = AiPatches {
        patches: Vec::new(),
        omitted: Vec::new(),
    };
    for (ix, delta) in diff.deltas().enumerate() {
        let old = delta.old_file();
        let new = delta.new_file();
        let path = if delta.status() == Delta::Deleted {
            old.path_bytes()
        } else {
            new.path_bytes()
        }
        .unwrap_or_default();
        let patch = staged_ai_patch(repository, diff, ix, path, [old, new], remaining)?;
        match patch {
            Ok(patch) => {
                remaining -= patch.text.len();
                evidence.patches.push(patch);
            }
            Err(reason) => evidence
                .omitted
                .push((lossy(path).escape_debug().to_string(), reason)),
        }
    }
    Ok(evidence)
}

fn staged_ai_patch(
    repository: &Repository,
    diff: &git2::Diff<'_>,
    ix: usize,
    path: &[u8],
    sides: [git2::DiffFile<'_>; 2],
    remaining: usize,
) -> Result<Result<StagedAiPatch, &'static str>, GitError> {
    for side in &sides {
        if let Some(bytes) = side.path_bytes()
            && let Err(reason) = check_ai_path(bytes)
        {
            return Ok(Err(reason));
        }
    }
    let Ok(path) = std::str::from_utf8(path) else {
        return Ok(Err("non-UTF-8 path"));
    };
    for side in sides {
        if side.id().is_zero() {
            continue;
        }
        if side.mode() == git2::FileMode::Commit {
            return Ok(Err("submodule"));
        }
        if !matches!(
            side.mode(),
            git2::FileMode::Blob
                | git2::FileMode::BlobExecutable
                | git2::FileMode::BlobGroupWritable
        ) {
            return Ok(Err("not a regular file"));
        }
        let blob = repository.find_blob(side.id())?;
        if blob.is_binary() || blob.content().contains(&0) {
            return Ok(Err("binary file"));
        }
        if std::str::from_utf8(blob.content()).is_err() {
            return Ok(Err("non-UTF-8 content"));
        }
    }
    let Some(mut patch) = git2::Patch::from_diff(diff, ix)? else {
        return Ok(Err("no text patch"));
    };
    if patch.size(true, true, true) > remaining {
        return Ok(Err(AI_EVIDENCE_LIMIT_REASON));
    }
    if patch.delta().flags().is_binary() {
        return Ok(Err("binary or oversized file"));
    }
    if patch.num_hunks() == 0 {
        return Ok(Err("no text changes"));
    }
    let (_, additions, deletions) = patch.line_stats()?;
    let Ok(text) = String::from_utf8(patch.to_buf()?.to_vec()) else {
        return Ok(Err("non-UTF-8 patch"));
    };
    if text.len() > remaining {
        return Ok(Err(AI_EVIDENCE_LIMIT_REASON));
    }
    Ok(Ok(StagedAiPatch {
        path: path.to_owned(),
        text,
        additions,
        deletions,
    }))
}

fn check_ai_path(path: &[u8]) -> Result<(), &'static str> {
    let path = std::str::from_utf8(path).map_err(|_| "non-UTF-8 path")?;
    if path.is_empty()
        || Path::new(path).is_absolute()
        || path.split('/').any(|part| matches!(part, "" | "." | ".."))
    {
        return Err("not a repository-relative path");
    }
    let basename = path
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if matches!(
        basename.as_str(),
        ".env" | ".netrc" | ".git-credentials" | "id_rsa" | "id_ed25519"
    ) || basename.starts_with(".env.")
        || [".pem", ".key", ".p12", ".pfx"]
            .iter()
            .any(|extension| basename.ends_with(extension))
    {
        return Err("potential credential file");
    }
    if image_kind(path).is_some() || basename.ends_with(".svg") || basename.ends_with(".svgz") {
        return Err("image");
    }
    Ok(())
}

pub fn unstaged_file_patch(
    workdir: &Path,
    path: &str,
    scope: &PatchScope,
    options: PatchOptions,
) -> Result<FilePatch, GitError> {
    let repository = Repository::open(workdir)?;
    let index = repository.index()?;
    let (mut diff_options, detect_renames) = scoped_options(options, path, scope);
    diff_options
        .include_untracked(true)
        .recurse_untracked_dirs(true)
        .show_untracked_content(true);
    let diff = repository.diff_index_to_workdir(Some(&index), Some(&mut diff_options))?;
    render_patch(
        &repository,
        diff,
        path,
        options,
        detect_renames,
        Some(workdir),
    )
}

// Only the matching file's patch is generated from `diff`, which may span
// more than `path` so that rename detection sees both sides of a rename.
// `workdir_side` is set when the new side of the diff is the working tree,
// whose files have no blob to read.
fn render_patch(
    repository: &Repository,
    mut diff: git2::Diff<'_>,
    path: &str,
    options: PatchOptions,
    detect_renames: bool,
    workdir_side: Option<&Path>,
) -> Result<FilePatch, GitError> {
    if detect_renames {
        diff.find_similar(Some(
            DiffFindOptions::new()
                .renames(true)
                .for_untracked(workdir_side.is_some()),
        ))?;
    }
    let matching = diff.deltas().position(|delta| {
        delta.new_file().path_bytes() == Some(path.as_bytes())
            || (delta.status() == Delta::Deleted
                && delta.old_file().path_bytes() == Some(path.as_bytes()))
    });
    let Some(ix) = matching else {
        // Status names files by their lossily decoded path, which can't name
        // a file whose path isn't valid UTF-8. Say so instead of showing an
        // empty diff; such a file can't be staged line by line.
        let lossy_match = |bytes: Option<&[u8]>| bytes.map(lossy).as_deref() == Some(path);
        if diff.deltas().any(|delta| {
            lossy_match(delta.new_file().path_bytes()) || lossy_match(delta.old_file().path_bytes())
        }) {
            return Err(GitError::Invalid(format!(
                "Ryft can't show the changes of “{path}” because its name isn't valid UTF-8."
            )));
        }
        return Ok(FilePatch::Text(Vec::new()));
    };
    let patch = git2::Patch::from_diff(&diff, ix)?;
    // libgit2 only knows a file is binary once the patch has loaded it.
    let binary = patch
        .as_ref()
        .is_none_or(|patch| patch.delta().flags().is_binary());
    if binary && let Some(kind) = image_kind(path) {
        let Some(delta) = diff.get_delta(ix) else {
            return Ok(FilePatch::Text(Vec::new()));
        };
        return image_patch(repository, &delta, kind, path, options, workdir_side);
    }
    let Some(mut patch) = patch else {
        let Some(delta) = diff.get_delta(ix) else {
            return Ok(FilePatch::Text(Vec::new()));
        };
        return Ok(FilePatch::Text(binary_header(&delta).into_bytes()));
    };
    let size = patch.size(true, true, true);
    if !options.force && size > MAX_PATCH_BYTES {
        return Ok(FilePatch::TooLarge { bytes: size });
    }
    Ok(FilePatch::Text(patch.to_buf()?.to_vec()))
}

fn image_patch(
    repository: &Repository,
    delta: &git2::DiffDelta<'_>,
    kind: ImageKind,
    path: &str,
    options: PatchOptions,
    workdir_side: Option<&Path>,
) -> Result<FilePatch, GitError> {
    let blob = |oid: Oid| -> Result<Vec<u8>, GitError> {
        Ok(repository.find_blob(oid)?.content().to_vec())
    };
    let old = match delta.status() {
        Delta::Added | Delta::Untracked => None,
        _ if delta.old_file().id().is_zero() => None,
        _ => Some(blob(delta.old_file().id())?),
    };
    let new = match (delta.status(), workdir_side) {
        (Delta::Deleted, _) => None,
        (_, Some(workdir)) => Some(std::fs::read(workdir.join(path))?),
        _ if delta.new_file().id().is_zero() => None,
        _ => Some(blob(delta.new_file().id())?),
    };
    if old.is_none() && new.is_none() {
        return Ok(FilePatch::Text(binary_header(delta).into_bytes()));
    }
    let bytes = old.as_ref().map_or(0, Vec::len) + new.as_ref().map_or(0, Vec::len);
    if !options.force && bytes > MAX_PATCH_BYTES {
        return Ok(FilePatch::TooLarge { bytes });
    }
    Ok(FilePatch::Image { kind, old, new })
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
    /// The line's exact bytes after the origin, without the `\n`.
    bytes: Vec<u8>,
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
    /// The exact bytes of the lines before the first hunk, without `\n`.
    header: Vec<Vec<u8>>,
    pub hunks: Vec<PatchHunk>,
}

fn hunk_start(range: &str) -> Option<u32> {
    range.split(',').next().and_then(|start| start.parse().ok())
}

/// Parses a single-file patch as produced by the `*_file_patch` functions.
/// Lines keep their exact bytes, so `partial_patch` writes back what Git
/// wrote, including carriage returns and non-UTF-8 content.
pub fn parse_patch(patch: &[u8]) -> ParsedPatch {
    let mut parsed = ParsedPatch {
        header: Vec::new(),
        hunks: Vec::new(),
    };
    let (mut old_line, mut new_line) = (0, 0);
    for line in patch.split_inclusive(|&byte| byte == b'\n') {
        let line = line.strip_suffix(b"\n").unwrap_or(line);
        if let Some(rest) = line.strip_prefix(b"@@ -") {
            // Only the ASCII ranges are read; the function context after
            // them may be in any encoding.
            let rest = String::from_utf8_lossy(rest);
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
            parsed.header.push(line.to_vec());
            continue;
        };
        let (origin, bytes) = match line.split_first() {
            Some((&origin @ (b'+' | b'-' | b' '), bytes)) => (char::from(origin), bytes),
            Some((b'\\', _)) => {
                if let Some(previous) = hunk.lines.last_mut() {
                    previous.no_newline = true;
                }
                continue;
            }
            None => (' ', &[][..]),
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
            bytes: bytes.to_vec(),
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
) -> Option<Vec<u8>> {
    let creates = patch
        .header
        .iter()
        .any(|line| line.starts_with(b"new file mode"));
    let deletes = patch
        .header
        .iter()
        .any(|line| line.starts_with(b"deleted file mode"));
    let mut every_change_selected = true;
    let mut text = Vec::new();
    for line in &patch.header {
        text.extend_from_slice(line);
        text.push(b'\n');
    }
    let mut any_change = false;
    for (hunk_index, hunk) in patch.hunks.iter().enumerate() {
        let mut body = Vec::new();
        let mut hunk_changes = false;
        for line in &hunk.lines {
            let origin = if line.origin == ' ' {
                Some(b' ')
            } else if selected(hunk_index, line) {
                hunk_changes = true;
                Some(if line.origin == '+' { b'+' } else { b'-' })
            } else {
                every_change_selected = false;
                match (line.origin, reverse) {
                    ('-', false) | ('+', true) => Some(b' '),
                    _ => None,
                }
            };
            if let Some(origin) = origin {
                body.push(origin);
                body.extend_from_slice(&line.bytes);
                body.push(b'\n');
                if line.no_newline {
                    body.extend_from_slice(b"\\ No newline at end of file\n");
                }
            }
        }
        if hunk_changes {
            any_change = true;
            text.extend_from_slice(
                format!("@@ -{},0 +{},0 @@\n", hunk.old_start, hunk.new_start).as_bytes(),
            );
            text.extend_from_slice(&body);
        }
    }
    let partial_unsupported = (deletes || (creates && reverse)) && !every_change_selected;
    (any_change && !partial_unsupported).then_some(text)
}

#[cfg(test)]
mod tests {
    use super::{ToolSource, difftool_arguments, parse_patch, partial_patch};
    use crate::test_support::TestRepo;

    #[test]
    fn staged_ai_evidence_comes_only_from_the_index_and_skips_private_or_oversized_files() {
        use super::{AI_EVIDENCE_BYTES, staged_ai_evidence, staged_ai_stamp};

        let repo = TestRepo::new().unwrap();
        repo.write("code.txt", "common\n").unwrap();
        repo.commit_all("Root").unwrap();
        repo.write("code.txt", "common\nstaged-marker\n").unwrap();
        repo.write(".ENV", "secret-marker\n").unwrap();
        repo.write(
            "oversized.txt",
            &format!("{}\n", "z".repeat(AI_EVIDENCE_BYTES)),
        )
        .unwrap();
        repo.git(&["add", "--", "code.txt", ".ENV", "oversized.txt"])
            .unwrap();
        repo.write("code.txt", "common\nstaged-marker\nworking-marker\n")
            .unwrap();
        let evidence = staged_ai_evidence(repo.workdir()).unwrap();
        assert_eq!(evidence.changes.patches.len(), 1);
        let patch = &evidence.changes.patches[0];
        assert_eq!(
            (&*patch.path, patch.additions, patch.deletions),
            ("code.txt", 1, 0)
        );
        assert!(patch.text.contains("+staged-marker"));
        for omitted in ["working-marker", "secret-marker", "oversized.txt"] {
            assert!(!patch.text.contains(omitted));
        }
        assert_eq!(
            evidence.changes.omitted,
            [
                (".ENV".into(), "potential credential file"),
                ("oversized.txt".into(), "48 KiB evidence limit"),
            ]
        );
        assert_eq!(staged_ai_stamp(repo.workdir()).unwrap(), evidence.stamp);
        repo.git(&["add", "--", "code.txt"]).unwrap();
        assert_ne!(staged_ai_stamp(repo.workdir()).unwrap(), evidence.stamp);
    }

    #[test]
    fn difftool_arguments_name_both_sides() {
        let repo = TestRepo::new().unwrap();
        repo.write("a.txt", "one\n").unwrap();
        let root = repo.commit_all("Root").unwrap();
        repo.write("a.txt", "two\n").unwrap();
        let second = repo.commit_all("Second").unwrap();
        let arguments = |source| difftool_arguments(repo.workdir(), source, "a.txt").unwrap();
        let (root_sha, second_sha) = (root.to_string(), second.to_string());
        let expected = |middle: &[&str]| {
            ["difftool", "-y"]
                .iter()
                .chain(middle)
                .chain(&["--", "a.txt"])
                .map(|argument| argument.to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            arguments(ToolSource::Commit(root)),
            expected(&["4b825dc642cb6eb9a060e54bf8d69288fbee4904", &root_sha])
        );
        assert_eq!(
            arguments(ToolSource::Commit(second)),
            expected(&[&root_sha, &second_sha])
        );
        assert_eq!(
            arguments(ToolSource::Compare {
                base: second,
                target: root
            }),
            expected(&[&second_sha, &root_sha])
        );
        assert_eq!(arguments(ToolSource::Staged), expected(&["--cached"]));
        assert_eq!(arguments(ToolSource::Unstaged), expected(&[]));
    }

    const PATCH: &[u8] = b"diff --git a/f.txt b/f.txt\nindex 1..2 100644\n--- a/f.txt\n+++ b/f.txt\n@@ -1,4 +1,4 @@\n one\n-two\n+TWO\n three\n four\n@@ -8,3 +8,4 @@\n eight\n nine\n+nine and a half\n ten\n";

    fn partial(
        patch: &[u8],
        reverse: bool,
        selected: impl Fn(usize, &super::PatchLine) -> bool,
    ) -> Option<String> {
        partial_patch(&parse_patch(patch), reverse, selected)
            .map(|bytes| String::from_utf8(bytes).unwrap())
    }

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
        let patch = partial(PATCH, false, |_, line| line.origin == '+').unwrap();
        assert!(patch.contains("@@ -1,0 +1,0 @@\n one\n two\n+TWO\n three\n four\n"));
        assert!(patch.contains("+nine and a half\n"));
        assert!(partial(PATCH, false, |_, _| false).is_none());
    }

    #[test]
    fn reverse_partial_keeps_unselected_additions_as_context() {
        let patch = partial(PATCH, true, |hunk, _| hunk == 0).unwrap();
        assert!(patch.contains("-two\n+TWO\n"));
        assert!(!patch.contains("@@ -8"));
        let only_deletion = partial(PATCH, true, |_, line| line.origin == '-').unwrap();
        assert!(only_deletion.contains(" one\n-two\n TWO\n three\n"));
    }

    #[test]
    fn partial_patches_keep_exact_line_bytes() {
        let patch = b"diff --git a/f.txt b/f.txt\n--- a/f.txt\n+++ b/f.txt\n@@ -1,2 +1,3 @@\n one\r\n-caf\xe9\r\n+CAF\xc9\r\n+end\n\\ No newline at end of file\n";
        let partial = partial_patch(&parse_patch(patch), false, |_, _| true).unwrap();
        let body = b"@@ -1,0 +1,0 @@\n one\r\n-caf\xe9\r\n+CAF\xc9\r\n+end\n\\ No newline at end of file\n";
        assert!(partial.ends_with(body));
    }

    #[test]
    fn partial_removal_of_a_created_file_is_refused() {
        let created = b"diff --git a/n.txt b/n.txt\nnew file mode 100644\n--- /dev/null\n+++ b/n.txt\n@@ -0,0 +1,2 @@\n+a\n+b\n";
        assert!(partial(created, true, |_, line| line.new_line == Some(1)).is_none());
        assert!(partial(created, true, |_, _| true).is_some());
        assert!(partial(created, false, |_, line| line.new_line == Some(1)).is_some());
    }
}
