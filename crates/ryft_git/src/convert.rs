//! Converts a repository to the other object format, SHA-1 or SHA-256.
//!
//! Git can't push or fetch between repositories of different formats, so a
//! local SHA-1 repository can't publish to a remote created as SHA-256. The
//! conversion rewrites every commit, tree and tag into a new git directory
//! with `git fast-export | git fast-import`, then swaps it in for `.git`.
//! The old git directory stays inside the new one as a backup.

use std::{
    ffi::OsStr,
    fs, io,
    path::{Path, PathBuf},
};

use git2::{ObjectFormat, Repository, RepositoryState};

use crate::{ExecContext, GitCli, GitError, RepoLocation, RunOptions};

/// Refs that carry what fast-export wouldn't export by itself: older stash
/// entries, a detached HEAD and the index. Removed again afterwards.
const TEMPORARY_REFS: &str = "refs/ryft-convert";

/// What converting the repository at a location would do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConversionCheck {
    pub current: ObjectFormat,
    pub target: ObjectFormat,
    /// Why the repository can't be converted now, in the interface's words.
    pub refusal: Option<String>,
    /// The repository has Git notes, which the conversion leaves behind:
    /// they name commits by their old IDs.
    pub has_notes: bool,
}

pub fn object_format_name(format: ObjectFormat) -> &'static str {
    match format {
        ObjectFormat::Sha1 => "SHA-1",
        ObjectFormat::Sha256 => "SHA-256",
    }
}

pub fn other_object_format(format: ObjectFormat) -> ObjectFormat {
    match format {
        ObjectFormat::Sha1 => ObjectFormat::Sha256,
        ObjectFormat::Sha256 => ObjectFormat::Sha1,
    }
}

/// The repository's object format.
pub fn object_format(workdir: &Path) -> Result<ObjectFormat, GitError> {
    Ok(Repository::open(workdir)?.object_format())
}

pub fn check_conversion(location: &RepoLocation) -> Result<ConversionCheck, GitError> {
    let repository = Repository::open(&location.workdir)?;
    let current = repository.object_format();
    let has_notes = repository.references_glob("refs/notes/*")?.next().is_some();
    Ok(ConversionCheck {
        current,
        target: other_object_format(current),
        refusal: refusal(&repository, location)?,
        has_notes,
    })
}

fn refusal(repository: &Repository, location: &RepoLocation) -> Result<Option<String>, GitError> {
    let reason = |text: &str| Ok(Some(text.to_string()));
    if repository.is_worktree() {
        return reason("Open the main worktree to convert this repository.");
    }
    if location.git_dir != location.workdir.join(".git") || !location.git_dir.is_dir() {
        return reason("Ryft converts only repositories whose Git data is in their .git folder.");
    }
    if repository.state() != RepositoryState::Clean {
        return reason("Finish or abort the merge, rebase, cherry-pick or revert first.");
    }
    let index = repository.index()?;
    if index.has_conflicts() {
        return reason("Resolve the conflicts first.");
    }
    if location.workdir.join(".gitmodules").exists()
        || index.iter().any(|entry| entry.mode == 0o160000)
    {
        return reason(
            "Repositories with submodules can't be converted: a submodule names a commit in another repository by its ID, and Git can't mix SHA-1 and SHA-256 IDs.",
        );
    }
    if fs::read_dir(location.git_dir.join("worktrees"))
        .is_ok_and(|mut entries| entries.next().is_some())
    {
        return reason("Remove the other worktrees of this repository first.");
    }
    if location.git_dir.join("shallow").exists() {
        return reason("Fetch the full history first: this clone has only part of it.");
    }
    let config = repository.config()?;
    let enabled = |key: &str| config.get_bool(key).unwrap_or(false);
    if config.get_string("extensions.partialclone").is_ok() {
        return reason(
            "Fetch every object first: this partial clone is missing some of the history.",
        );
    }
    if enabled("core.sparseCheckout") {
        return reason("Turn off sparse checkout first.");
    }
    Ok(None)
}

/// Converts the repository at `location` to the other object format. On
/// failure the repository is left as it was.
pub fn convert_object_format(
    git: &GitCli,
    location: &RepoLocation,
    target: ObjectFormat,
    context: &ExecContext,
    options: RunOptions,
) -> Result<(), GitError> {
    let check = check_conversion(location)?;
    if check.current == target {
        return Err(GitError::Invalid(format!(
            "This repository already uses {}.",
            object_format_name(target)
        )));
    }
    if let Some(refusal) = check.refusal {
        return Err(GitError::Invalid(refusal));
    }
    let workdir = &location.workdir;
    let git_dir = &location.git_dir;
    let staging = workdir.join(".git-ryft-convert");
    if staging.exists() {
        fs::remove_dir_all(&staging)?;
    }
    let backup_name = format!("{}-backup", format_key(check.current));
    if git_dir.join(&backup_name).exists() {
        return Err(GitError::Invalid(format!(
            "Move .git/{backup_name}, the backup of an earlier conversion, out of the way first."
        )));
    }

    let run = |cwd: &Path, args: &[&OsStr]| {
        git.run(cwd, args, context, RunOptions::default())
            .map(|output| output.stdout)
    };
    let mark = |name: &str, target: &str| {
        run(
            workdir,
            &[
                OsStr::new("update-ref"),
                OsStr::new(&format!("{TEMPORARY_REFS}/{name}")),
                OsStr::new(target),
            ],
        )
    };

    let repository = Repository::open(workdir)?;
    let head = repository.find_reference("HEAD")?;
    let head_target = head.symbolic_target()?.map(str::to_string);
    if head_target.is_none() {
        mark("head", "HEAD")?;
    }
    let mut stashes = Vec::new();
    {
        let mut repository = Repository::open(workdir)?;
        repository.stash_foreach(|_, message, oid| {
            stashes.push((*oid, message.to_string()));
            true
        })?;
    }
    for (index, (oid, _)) in stashes.iter().enumerate() {
        mark(&format!("stash/{index}"), &oid.to_string())?;
    }
    let index_tree = run(workdir, &[OsStr::new("write-tree")])?;
    // Only a carrier for the index tree; it never reaches a branch.
    let carrier = ExecContext {
        identity: Some(crate::Identity {
            name: "Ryft".to_string(),
            email: "ryft@localhost".to_string(),
        }),
        ..context.clone()
    };
    let index_commit = git.run(
        workdir,
        &[
            OsStr::new("commit-tree"),
            OsStr::new("--no-gpg-sign"),
            OsStr::new(index_tree.trim()),
        ],
        &carrier,
        RunOptions {
            stdin: Some(b"index".to_vec()),
            ..RunOptions::default()
        },
    )?;
    mark("index", index_commit.stdout.trim())?;
    let refs_file = repository
        .config()?
        .get_string("extensions.refstorage")
        .ok();
    drop(head);
    drop(repository);

    let built = build(
        git,
        location,
        context,
        options,
        &staging,
        check.target,
        refs_file.as_deref(),
        head_target.as_deref(),
        &stashes,
    );
    // The old repository keeps no trace of the conversion.
    if let Err(error) = run(
        workdir,
        &[
            OsStr::new("for-each-ref"),
            OsStr::new("--format=delete %(refname)"),
            OsStr::new(TEMPORARY_REFS),
        ],
    )
    .and_then(|commands| {
        git.run(
            workdir,
            &[OsStr::new("update-ref"), OsStr::new("--stdin")],
            context,
            RunOptions {
                stdin: Some(commands.into_bytes()),
                ..RunOptions::default()
            },
        )
    }) {
        tracing::warn!("couldn't remove the conversion refs: {error}");
    }
    if let Err(error) = built {
        if let Err(cleanup) = fs::remove_dir_all(&staging) {
            tracing::warn!("couldn't remove {}: {cleanup}", staging.display());
        }
        return Err(error);
    }

    swap(git_dir, &staging, &backup_name)?;
    // The new index has the staged content but no file stat data yet.
    if let Err(error) = run(
        workdir,
        &[
            OsStr::new("update-index"),
            OsStr::new("-q"),
            OsStr::new("--refresh"),
        ],
    ) {
        tracing::debug!("refreshing the index after the conversion: {error}");
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn build(
    git: &GitCli,
    location: &RepoLocation,
    context: &ExecContext,
    options: RunOptions,
    staging: &Path,
    target: ObjectFormat,
    refs_file: Option<&str>,
    head_target: Option<&str>,
    stashes: &[(git2::Oid, String)],
) -> Result<(), GitError> {
    let workdir = &location.workdir;
    let git_dir = &location.git_dir;
    let format = format!("--object-format={}", format_key(target));
    let mut init = vec![
        OsStr::new("init"),
        OsStr::new("-q"),
        OsStr::new("--bare"),
        OsStr::new(&format),
    ];
    let ref_format = refs_file.map(|refs| format!("--ref-format={refs}"));
    if let Some(ref_format) = &ref_format {
        init.push(OsStr::new(ref_format));
    }
    init.push(staging.as_os_str());
    git.run(workdir, &init, context, RunOptions::default())?;

    // Remotes, upstreams, identity and every other setting come along.
    fs::copy(git_dir.join("config"), staging.join("config"))?;
    let config_file = staging.join("config");
    let set_config = |args: &[&str]| {
        let mut arguments = vec![
            OsStr::new("config"),
            OsStr::new("--file"),
            config_file.as_os_str(),
        ];
        arguments.extend(args.iter().map(OsStr::new));
        git.run(workdir, &arguments, context, RunOptions::default())
    };
    set_config(&["core.repositoryformatversion", "1"])?;
    match target {
        ObjectFormat::Sha256 => {
            set_config(&["extensions.objectformat", "sha256"])?;
        }
        ObjectFormat::Sha1 => {
            // Missing when the old config never had it, which is fine.
            set_config(&["--unset-all", "extensions.objectformat"]).ok();
        }
    }
    for name in ["hooks", "info", "lfs"] {
        let source = git_dir.join(name);
        if source.exists() {
            let destination = staging.join(name);
            if destination.exists() {
                fs::remove_dir_all(&destination)?;
            }
            copy_tree(&source, &destination)?;
        }
    }
    for name in ["description", "COMMIT_EDITMSG"] {
        let source = git_dir.join(name);
        if source.is_file() {
            fs::copy(&source, staging.join(name))?;
        }
    }

    let temporary = format!("--glob={TEMPORARY_REFS}/*");
    let export: [&OsStr; 9] = [
        OsStr::new("fast-export"),
        OsStr::new("--branches"),
        OsStr::new("--tags"),
        OsStr::new(&temporary),
        OsStr::new("--signed-tags=strip"),
        OsStr::new("--reencode=no"),
        OsStr::new("--fake-missing-tagger"),
        OsStr::new("--use-done-feature"),
        OsStr::new("--progress=1000"),
    ];
    let git_dir_arg = format!("--git-dir={}", staging.display());
    let import = [
        OsStr::new(&git_dir_arg),
        OsStr::new("fast-import"),
        OsStr::new("--quiet"),
    ];
    git.pipe(workdir, &export, &import, context, options)?;

    let in_new = |args: &[&str]| {
        let mut arguments = vec![OsStr::new(&git_dir_arg)];
        arguments.extend(args.iter().map(OsStr::new));
        git.run(workdir, &arguments, context, RunOptions::default())
    };
    // The newest entry is pushed last, as `git stash` would have.
    for (index, (_, message)) in stashes.iter().enumerate().rev() {
        in_new(&[
            "update-ref",
            "--create-reflog",
            "-m",
            message,
            "refs/stash",
            &format!("{TEMPORARY_REFS}/stash/{index}"),
        ])?;
    }
    match head_target {
        Some(target) => in_new(&["symbolic-ref", "HEAD", target])?,
        None => in_new(&[
            "update-ref",
            "--no-deref",
            "HEAD",
            &format!("{TEMPORARY_REFS}/head"),
        ])?,
    };
    let index_file = staging.join("index");
    let mut context = context.clone();
    context.env.push((
        "GIT_INDEX_FILE".to_string(),
        index_file.display().to_string(),
    ));
    git.run(
        workdir,
        &[
            OsStr::new(&git_dir_arg),
            OsStr::new("read-tree"),
            OsStr::new(&format!("{TEMPORARY_REFS}/index^{{tree}}")),
        ],
        &context,
        RunOptions::default(),
    )?;
    let names = in_new(&["for-each-ref", "--format=delete %(refname)", TEMPORARY_REFS])?;
    let mut arguments = vec![OsStr::new(&git_dir_arg)];
    arguments.extend([OsStr::new("update-ref"), OsStr::new("--stdin")]);
    git.run(
        workdir,
        &arguments,
        &ExecContext::default(),
        RunOptions {
            stdin: Some(names.stdout.into_bytes()),
            ..RunOptions::default()
        },
    )?;
    set_config(&["core.bare", "false"])?;
    in_new(&["fsck", "--connectivity-only", "--no-progress"])?;
    Ok(())
}

/// Puts `staging` in place of `git_dir` and the old git dir inside it as
/// `backup_name`. Each failed step undoes the ones before it.
fn swap(git_dir: &Path, staging: &Path, backup_name: &str) -> Result<(), GitError> {
    let old = git_dir.with_file_name(".git-ryft-old");
    if old.exists() {
        return Err(GitError::Invalid(format!(
            "Move {} out of the way first.",
            old.display()
        )));
    }
    fs::rename(git_dir, &old)?;
    if let Err(error) = fs::rename(staging, git_dir) {
        restore(&old, git_dir);
        return Err(error.into());
    }
    if let Err(error) = fs::rename(&old, git_dir.join(backup_name)) {
        // The converted repository is complete; only the backup's place differs.
        tracing::warn!(
            "couldn't move the backup into {}: {error}",
            git_dir.display()
        );
    }
    Ok(())
}

fn restore(old: &Path, git_dir: &Path) {
    if let Err(error) = fs::rename(old, git_dir) {
        tracing::error!(
            "couldn't move {} back to {}: {error}",
            old.display(),
            git_dir.display()
        );
    }
}

fn copy_tree(source: &Path, destination: &PathBuf) -> io::Result<()> {
    fs::create_dir_all(destination)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let target = destination.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else if kind.is_symlink() {
            #[cfg(unix)]
            std::os::unix::fs::symlink(fs::read_link(entry.path())?, &target)?;
            #[cfg(not(unix))]
            fs::copy(entry.path(), &target).map(|_| ())?;
        } else {
            fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

fn format_key(format: ObjectFormat) -> &'static str {
    match format {
        ObjectFormat::Sha1 => "sha1",
        ObjectFormat::Sha256 => "sha256",
    }
}
