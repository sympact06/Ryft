use std::{
    ffi::OsString,
    fs, io,
    path::{Component, Path, PathBuf},
};

use git2::{DiffOptions, ErrorCode, FileMode, Oid, Repository, build::TreeUpdateBuilder};

use crate::{
    ExecContext, GitCli, GitError, ImageKind, MAX_PATCH_BYTES, Operation, RepoLocation, RunOptions,
    diff::image_kind,
    status::is_lfs,
    undo::{Capture, MAX_SAVED_FILE_BYTES, SavedFile, file_state, head_position},
};

const SYMLINK_MODE: u32 = 0o120000;
const EXECUTABLE_MODE: u32 = 0o100755;
const GITLINK_MODE: u32 = 0o160000;

/// The state a restore was previewed in. The restore runs only while the
/// repository is still in it: same HEAD, same staged entry and the same
/// working file, down to its bytes and kind.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RestoreExpectation {
    head_branch: Option<String>,
    head: Option<Oid>,
    /// The stage-0 blob and mode of the path, `None` when it isn't in the index.
    staged: Option<(Oid, u32)>,
    /// The working file, `None` when there's none.
    working: Option<SavedFile>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RestoreFileKind {
    Regular,
    Executable,
    Symlink,
}

/// One side of a restore: the working copy or the version.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RestoreSide {
    pub kind: RestoreFileKind,
    pub bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RestoreContent {
    /// The patch from the working copy to the version, as Git wrote it;
    /// empty when their contents are the same.
    Text(Vec<u8>),
    /// The text patch is over [`MAX_PATCH_BYTES`] and wasn't loaded.
    TooLarge { bytes: usize },
    /// An image: the working copy (`None` when there's none) and the version.
    Image {
        kind: ImageKind,
        old: Option<Vec<u8>>,
        new: Vec<u8>,
    },
    /// Binary content other than an image, which replaces the working copy
    /// as a whole.
    Binary,
    /// A Git LFS pointer: the object the version refers to.
    Lfs { object: String, size: u64 },
}

/// What restoring a file's version shows before it runs, with the operation
/// that restores exactly what was shown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RestorePreview {
    pub oid: Oid,
    pub source_path: String,
    pub path: String,
    /// `None` when the working copy has no file at `path`.
    pub working: Option<RestoreSide>,
    pub version: RestoreSide,
    pub content: RestoreContent,
    pub operation: Operation,
}

/// The file `source_path` of commit `oid`.
struct Source {
    blob: Oid,
    mode: u32,
    bytes: u64,
}

fn invalid(message: impl Into<String>) -> GitError {
    GitError::Invalid(message.into())
}

fn changed() -> GitError {
    invalid("The file changed. Review the restore again.")
}

/// Previews restoring the version of `source_path` at `oid` to `path` in the
/// working tree: the changes from the working copy to that version.
/// `source_path` differs from `path` for a version from before a rename.
pub fn preview_file_restore(
    workdir: &Path,
    oid: Oid,
    source_path: &str,
    path: &str,
    force_large_preview: bool,
) -> Result<RestorePreview, GitError> {
    check_restore_path(workdir, path)?;
    let repository = Repository::open(workdir)?;
    let source = source_entry(&repository, oid, source_path)?;
    if source.bytes > MAX_SAVED_FILE_BYTES {
        return Err(invalid(format!(
            "Ryft can't keep an undo copy of this version (over {} MB), so it can't restore it.",
            MAX_SAVED_FILE_BYTES / (1024 * 1024)
        )));
    }
    // A preview only goes with the state it was computed in: when the file
    // changes while it's computed, it is computed again.
    for _ in 0..3 {
        let before = expectation(&repository, workdir, path)?;
        let (working, version, content) = compare(
            &repository,
            workdir,
            oid,
            &source,
            source_path,
            path,
            force_large_preview,
        )?;
        if expectation(&repository, workdir, path)? != before {
            continue;
        }
        return Ok(RestorePreview {
            oid,
            source_path: source_path.to_string(),
            path: path.to_string(),
            working,
            version,
            content,
            operation: Operation::RestoreFile {
                oid,
                source_path: source_path.to_string(),
                path: path.to_string(),
                expected: before,
            },
        });
    }
    Err(invalid(
        "The file keeps changing, so Ryft can't show the restore. Try again once it settles.",
    ))
}

/// Writes the version of `source_path` at `oid` to `path`, leaving the index
/// alone, while the repository is still in the `expected` state.
pub(crate) fn run_restore(
    git: &GitCli,
    location: &RepoLocation,
    context: &ExecContext,
    oid: Oid,
    source_path: &str,
    path: &str,
    expected: &RestoreExpectation,
) -> Result<(), GitError> {
    let workdir = location.workdir.as_path();
    check_restore_path(workdir, path)?;
    let repository = Repository::open(workdir)?;
    if expectation(&repository, workdir, path)? != *expected {
        return Err(changed());
    }
    let source = source_entry(&repository, oid, source_path)?;
    // Git checks the version out once, into a private folder on the same
    // volume, through an index of its own: its filters, line endings and
    // file modes apply to the file's real name, and the real index and the
    // working file stay untouched until the result is renamed into place.
    let temp = tempfile::Builder::new()
        .prefix(".ryft-restore-")
        .tempdir_in(existing_ancestor(workdir, path))?;
    let index_file = temp.path().join("index");
    let Some(index_file) = index_file.to_str() else {
        return Err(invalid(
            "Ryft can't restore files in a folder whose path isn't valid UTF-8.",
        ));
    };
    let mut context = context.clone();
    context
        .env
        .push(("GIT_INDEX_FILE".to_string(), index_file.to_string()));
    let record = format!("{:o} {}\t{path}\0", source.mode, source.blob);
    git.run(
        workdir,
        &[
            "update-index".as_ref(),
            "-z".as_ref(),
            "--index-info".as_ref(),
        ],
        &context,
        RunOptions {
            stdin: Some(record.into_bytes()),
            ..RunOptions::default()
        },
    )?;
    let output = temp.path().join("version");
    let mut prefix = OsString::from("--prefix=");
    prefix.push(output.as_os_str());
    prefix.push("/");
    git.run(
        workdir,
        &[
            "checkout-index".as_ref(),
            "--all".as_ref(),
            prefix.as_os_str(),
        ],
        &context,
        RunOptions::default(),
    )?;
    let prepared = output.join(path);
    let metadata = fs::symlink_metadata(&prepared)?;
    let expected_kind = if source.mode == SYMLINK_MODE {
        // Without core.symlinks Git writes a link as a file of its target.
        metadata.file_type().is_symlink() || metadata.is_file()
    } else {
        metadata.is_file()
    };
    if !expected_kind || metadata.len() > MAX_SAVED_FILE_BYTES {
        return Err(invalid(format!(
            "Git didn't check out {path} as a file Ryft can keep an undo copy of, so Ryft left it alone."
        )));
    }
    // Filters can take a while; the file must still be as previewed.
    let repository = Repository::open(workdir)?;
    check_restore_path(workdir, path)?;
    if expectation(&repository, workdir, path)? != *expected {
        return Err(changed());
    }
    let target = workdir.join(path);
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::rename(&prepared, &target)?;
    Ok(())
}

/// Whether every folder on the way to `path` in `workdir` is a real folder
/// or missing; a link or a file there would put the write somewhere else.
pub(crate) fn parents_are_folders(workdir: &Path, path: &str) -> Result<bool, GitError> {
    let mut current = workdir.to_path_buf();
    let mut components: Vec<&str> = path.split('/').collect();
    components.pop();
    for component in components {
        current.push(component);
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                return Ok(false);
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
            Err(error) => return Err(error.into()),
        }
    }
    Ok(true)
}

/// The deepest folder of `path`'s parents that exists.
fn existing_ancestor(workdir: &Path, path: &str) -> PathBuf {
    let mut current = workdir.to_path_buf();
    let mut components: Vec<&str> = path.split('/').collect();
    components.pop();
    for component in components {
        let next = current.join(component);
        if !next.is_dir() {
            break;
        }
        current = next;
    }
    current
}

/// Whether `component` names the repository's `.git` folder on some
/// platform: case-insensitively, with the trailing dots and spaces Windows
/// drops, an NTFS stream suffix, the 8.3 short name, or code points HFS+
/// ignores.
fn is_git_alias(component: &str) -> bool {
    let folded: String = component
        .chars()
        .filter(|character| {
            !matches!(
                *character as u32,
                0x200C..=0x200F | 0x202A..=0x202E | 0x206A..=0x206F | 0xFEFF
            )
        })
        .collect::<String>()
        .to_lowercase();
    let name = folded.split(':').next().unwrap_or_default();
    let name = name.trim_end_matches([' ', '.']);
    name == ".git" || name == "git~1"
}

/// Refuses a `path` Ryft can't write safely: anything but an exact relative
/// path inside the working tree, a path into `.git`, one through a link or
/// a file, or a folder.
fn check_restore_path(workdir: &Path, path: &str) -> Result<(), GitError> {
    let refuse = |reason: &str| invalid(format!("Ryft can't restore “{path}”: {reason}."));
    if path.contains(char::REPLACEMENT_CHARACTER) {
        return Err(refuse("its name isn't valid UTF-8"));
    }
    if path.is_empty() || path.contains('\0') || (cfg!(windows) && path.contains('\\')) {
        return Err(refuse("it isn't a file path in this repository"));
    }
    for component in path.split('/') {
        let mut parts = Path::new(component).components();
        let single = matches!(
            (parts.next(), parts.next()),
            (Some(Component::Normal(_)), None)
        );
        if !single || component == "." || component == ".." {
            return Err(refuse("it isn't a file path in this repository"));
        }
        if is_git_alias(component) {
            return Err(refuse("it is inside the Git folder"));
        }
    }
    if !parents_are_folders(workdir, path)? {
        return Err(refuse(
            "a folder on its way is a link or a file in the working copy",
        ));
    }
    match fs::symlink_metadata(workdir.join(path)) {
        Ok(metadata) if metadata.is_dir() => Err(refuse("it is a folder in the working copy")),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn source_entry(repository: &Repository, oid: Oid, source_path: &str) -> Result<Source, GitError> {
    if source_path.contains(char::REPLACEMENT_CHARACTER) {
        return Err(invalid(format!(
            "Ryft can't restore “{source_path}” because its name isn't valid UTF-8."
        )));
    }
    let tree = repository.find_commit(oid)?.tree()?;
    let entry = match tree.get_path(Path::new(source_path)) {
        Ok(entry) => entry,
        Err(error) if error.code() == ErrorCode::NotFound => {
            return Err(invalid("This file does not exist at this commit."));
        }
        Err(error) => return Err(error.into()),
    };
    let mode = entry.filemode() as u32;
    if mode & 0o170000 != 0o100000 && mode != SYMLINK_MODE {
        return Err(invalid(format!(
            "{source_path} isn't a file at this commit, so Ryft can't restore it."
        )));
    }
    let blob = repository.find_blob(entry.id())?;
    Ok(Source {
        blob: entry.id(),
        mode: if mode == SYMLINK_MODE || mode == EXECUTABLE_MODE {
            mode
        } else {
            0o100644
        },
        bytes: blob.size() as u64,
    })
}

/// Reads the state a restore of `path` depends on.
fn expectation(
    repository: &Repository,
    workdir: &Path,
    path: &str,
) -> Result<RestoreExpectation, GitError> {
    let (head_branch, head) = head_position(repository)?;
    let mut index = repository.index()?;
    index.read(false)?;
    let file = Path::new(path);
    if (1..=3).any(|stage| index.get_path(file, stage).is_some()) {
        return Err(invalid(format!(
            "{path} has unresolved conflicts. Resolve them before restoring it."
        )));
    }
    let staged = index.get_path(file, 0).map(|entry| (entry.id, entry.mode));
    if staged.is_some_and(|(_, mode)| mode == GITLINK_MODE) {
        return Err(invalid(format!(
            "{path} is a submodule, so Ryft can't restore it as a file."
        )));
    }
    let Some(working) = file_state(repository, workdir, path, Capture::Hash)? else {
        return Err(invalid(format!(
            "Ryft can't keep an undo copy of {path} (over {} MB), so it can't restore it.",
            MAX_SAVED_FILE_BYTES / (1024 * 1024)
        )));
    };
    Ok(RestoreExpectation {
        head_branch,
        head,
        staged,
        working,
    })
}

fn side_kind(mode: u32) -> RestoreFileKind {
    match mode {
        SYMLINK_MODE => RestoreFileKind::Symlink,
        EXECUTABLE_MODE => RestoreFileKind::Executable,
        _ => RestoreFileKind::Regular,
    }
}

fn working_side(full: &Path) -> Result<Option<RestoreSide>, GitError> {
    let metadata = match fs::symlink_metadata(full) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let kind = if metadata.file_type().is_symlink() {
        RestoreFileKind::Symlink
    } else if is_executable(&metadata) {
        RestoreFileKind::Executable
    } else {
        RestoreFileKind::Regular
    };
    Ok(Some(RestoreSide {
        kind,
        bytes: metadata.len(),
    }))
}

fn is_executable(metadata: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        false
    }
}

/// The working copy, the version and what changes from one to the other.
fn compare(
    repository: &Repository,
    workdir: &Path,
    oid: Oid,
    source: &Source,
    source_path: &str,
    path: &str,
    force_large_preview: bool,
) -> Result<(Option<RestoreSide>, RestoreSide, RestoreContent), GitError> {
    let full = workdir.join(path);
    let working = working_side(&full)?;
    let mut version = RestoreSide {
        kind: side_kind(source.mode),
        bytes: source.bytes,
    };
    if is_lfs(repository, path) {
        let blob = repository.find_blob(source.blob)?;
        let Some((object, size)) = lfs_pointer(blob.content()) else {
            return Err(invalid(
                "This version isn't a valid Git LFS pointer, so Ryft can't restore it.",
            ));
        };
        if !lfs_object_exists(repository, &object) {
            return Err(invalid(
                "The Git LFS file of this version isn't downloaded. Pull LFS files, then try again.",
            ));
        }
        version.bytes = size;
        return Ok((working, version, RestoreContent::Lfs { object, size }));
    }
    // The commit's own tree when the name didn't change; otherwise a tree
    // that holds only the version under its current name. Nothing refers to
    // that tree: no ref, commit or index entry.
    let tree = if source_path == path {
        repository.find_commit(oid)?.tree()?
    } else {
        let empty = repository.find_tree(repository.treebuilder(None)?.write()?)?;
        let mode = match source.mode {
            SYMLINK_MODE => FileMode::Link,
            EXECUTABLE_MODE => FileMode::BlobExecutable,
            _ => FileMode::Blob,
        };
        let id = TreeUpdateBuilder::new()
            .upsert(path, source.blob, mode)
            .create_updated(repository, &empty)?;
        repository.find_tree(id)?
    };
    let mut options = DiffOptions::new();
    options
        .pathspec(path)
        .disable_pathspec_match(true)
        .include_untracked(true)
        .include_ignored(true)
        .include_typechange(true)
        .ignore_whitespace(false)
        // The working copy is the old side, the version the new one.
        .reverse(true);
    let diff = repository.diff_tree_to_workdir(Some(&tree), Some(&mut options))?;
    if diff.deltas().len() == 0 {
        return Ok((working, version, RestoreContent::Text(Vec::new())));
    }
    let patch = git2::Patch::from_diff(&diff, 0)?;
    let binary = patch
        .as_ref()
        .is_none_or(|patch| patch.delta().flags().is_binary());
    if binary {
        let content = match image_kind(path) {
            Some(kind) => {
                let old = match working {
                    Some(RestoreSide {
                        kind: RestoreFileKind::Regular | RestoreFileKind::Executable,
                        ..
                    }) => Some(fs::read(&full)?),
                    _ => None,
                };
                let new = repository.find_blob(source.blob)?.content().to_vec();
                let bytes = old.as_ref().map_or(0, Vec::len) + new.len();
                if !force_large_preview && bytes > MAX_PATCH_BYTES {
                    RestoreContent::TooLarge { bytes }
                } else {
                    RestoreContent::Image { kind, old, new }
                }
            }
            None => RestoreContent::Binary,
        };
        return Ok((working, version, content));
    }
    let Some(mut patch) = patch else {
        return Ok((working, version, RestoreContent::Binary));
    };
    let size = patch.size(true, true, true);
    if !force_large_preview && size > MAX_PATCH_BYTES {
        return Ok((working, version, RestoreContent::TooLarge { bytes: size }));
    }
    Ok((
        working,
        version,
        RestoreContent::Text(patch.to_buf()?.to_vec()),
    ))
}

/// The object id and size a Git LFS pointer names.
pub(crate) fn lfs_pointer(content: &[u8]) -> Option<(String, u64)> {
    let text = std::str::from_utf8(content).ok()?;
    let mut lines = text.lines();
    if !lines
        .next()?
        .starts_with("version https://git-lfs.github.com/spec/")
    {
        return None;
    }
    let mut object = None;
    let mut size = None;
    for line in lines {
        if let Some(hash) = line.strip_prefix("oid sha256:") {
            if hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return None;
            }
            object = Some(hash.to_string());
        } else if let Some(bytes) = line.strip_prefix("size ") {
            size = Some(bytes.parse().ok()?);
        }
    }
    Some((object?, size?))
}

/// Whether Git LFS has the object `object` in this repository's store.
fn lfs_object_exists(repository: &Repository, object: &str) -> bool {
    repository
        .commondir()
        .join("lfs")
        .join("objects")
        .join(&object[..2])
        .join(&object[2..4])
        .join(object)
        .is_file()
}

#[cfg(test)]
mod tests {
    use super::{is_git_alias, lfs_pointer};

    #[test]
    fn git_aliases_cover_platform_spellings() {
        for alias in [
            ".git",
            ".GIT",
            ".git.",
            ".git ",
            "git~1",
            ".git::$INDEX_ALLOCATION",
        ] {
            assert!(is_git_alias(alias), "{alias}");
        }
        assert!(is_git_alias(".g\u{200c}it"));
        for name in [".gitignore", "git", ".github", "a.git"] {
            assert!(!is_git_alias(name), "{name}");
        }
    }

    #[test]
    fn lfs_pointers_name_their_object_and_size() {
        let object = "a".repeat(64);
        let pointer =
            format!("version https://git-lfs.github.com/spec/v1\noid sha256:{object}\nsize 12\n");
        assert_eq!(lfs_pointer(pointer.as_bytes()), Some((object, 12)));
        assert_eq!(lfs_pointer(b"plain text\n"), None);
        assert_eq!(
            lfs_pointer(b"version https://git-lfs.github.com/spec/v1\noid sha256:short\nsize 1\n"),
            None
        );
    }
}
