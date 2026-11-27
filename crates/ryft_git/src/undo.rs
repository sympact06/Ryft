use std::{collections::BTreeMap, ffi::OsStr, fs, io, path::Path};

use git2::{ConfigLevel, ErrorCode, ObjectType, Oid, Repository, RepositoryState, StatusOptions};

use crate::{
    ExecContext, GitCli, GitError, Operation, PatchKind, RepoLocation, ResetMode, RunOptions,
};

const MAX_SAVED_FILE_BYTES: u64 = 256 * 1024 * 1024;

/// A finished Git operation that can be reverted and reapplied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UndoEntry {
    label: String,
    change: Change,
}

/// The repository state captured before an operation runs; `finish` turns it
/// into an [`UndoEntry`] once the operation is done.
pub struct PendingUndo {
    label: String,
    before: Before,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HeadMode {
    Soft,
    Mixed,
    Keep,
}

impl HeadMode {
    fn flag(self) -> &'static str {
        match self {
            HeadMode::Soft => "--soft",
            HeadMode::Mixed => "--mixed",
            HeadMode::Keep => "--keep",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum HeadTarget {
    Branch(String),
    Detached(Oid),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CreatedBranch {
    name: String,
    oid: Oid,
    upstream: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RefChange {
    name: String,
    before: Option<Oid>,
    after: Option<Oid>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ConfigChange {
    key: String,
    before: Option<String>,
    after: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FileKind {
    Regular { executable: bool },
    Symlink,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SavedFile {
    blob: Oid,
    kind: FileKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FileChange {
    path: String,
    before: Option<SavedFile>,
    after: Option<SavedFile>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Change {
    Head {
        mode: HeadMode,
        branch: Option<String>,
        before: Option<Oid>,
        after: Oid,
    },
    HardReset {
        branch: Option<String>,
        before: Oid,
        after: Oid,
        saved: Option<Oid>,
    },
    Checkout {
        before: HeadTarget,
        after: HeadTarget,
        created: Vec<CreatedBranch>,
    },
    Refs {
        refs: Vec<RefChange>,
        config: Vec<ConfigChange>,
    },
    RenameBranch {
        old: String,
        new: String,
    },
    Files(Vec<FileChange>),
    StashPush {
        oid: Oid,
    },
    StashDrop {
        oid: Oid,
        message: String,
    },
    Remote {
        name: String,
        before: Option<String>,
        after: Option<String>,
    },
    Config(Vec<ConfigChange>),
}

enum Before {
    Head {
        mode: HeadMode,
        branch: Option<String>,
        oid: Option<Oid>,
    },
    HardReset {
        branch: Option<String>,
        oid: Oid,
        saved: Option<Oid>,
    },
    Checkout {
        target: HeadTarget,
        branches: BTreeMap<String, Oid>,
    },
    Refs {
        refs: Vec<(String, Option<Oid>)>,
        config: Vec<(String, Option<String>)>,
    },
    RenameBranch {
        old: String,
        new: String,
    },
    Files(Vec<(String, Option<SavedFile>)>),
    StashPush {
        top: Option<Oid>,
    },
    StashDrop {
        oid: Oid,
        message: String,
    },
    Remote {
        name: String,
        url: Option<String>,
    },
    Config(Vec<(String, Option<String>)>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Direction {
    Undo,
    Redo,
}

impl Direction {
    /// Returns the state the repository must be in, then the state to move to.
    fn sides<T>(self, before: T, after: T) -> (T, T) {
        match self {
            Direction::Undo => (after, before),
            Direction::Redo => (before, after),
        }
    }
}

#[derive(Clone, Copy)]
enum Capture {
    Store,
    Hash,
}

/// Records what `operation` is about to change, or `None` when it can't be
/// undone.
pub fn prepare_undo(
    git: &GitCli,
    location: &RepoLocation,
    context: &ExecContext,
    operation: &Operation,
) -> Result<Option<PendingUndo>, GitError> {
    let mut repository = Repository::open(&location.workdir)?;
    let before = match operation {
        Operation::Commit { .. }
        | Operation::Reset {
            mode: ResetMode::Soft,
            ..
        } => head_before(&repository, HeadMode::Soft)?,
        Operation::Reset {
            mode: ResetMode::Mixed,
            ..
        } => head_before(&repository, HeadMode::Mixed)?,
        Operation::Merge { .. }
        | Operation::Rebase { .. }
        | Operation::InteractiveRebase { .. }
        | Operation::CherryPick { .. }
        | Operation::Revert { .. }
        | Operation::Pull(_) => head_before(&repository, HeadMode::Keep)?,
        Operation::Reset {
            mode: ResetMode::Hard,
            ..
        } => match head_position(&repository)? {
            (branch, Some(oid)) => {
                let output = run_git(git, location, context, &["stash", "create"])?;
                let saved = output.trim();
                let saved = if saved.is_empty() {
                    None
                } else {
                    Some(Oid::from_str(saved)?)
                };
                Some(Before::HardReset { branch, oid, saved })
            }
            (_, None) => None,
        },
        Operation::Switch(_)
        | Operation::StashAndSwitch(_)
        | Operation::CreateBranch { checkout: true, .. } => head_target(&repository)?
            .map(|target| -> Result<Before, GitError> {
                Ok(Before::Checkout {
                    target,
                    branches: local_branches(&repository)?,
                })
            })
            .transpose()?,
        Operation::CreateBranch {
            name,
            checkout: false,
            ..
        } => Some(refs_before(
            &repository,
            vec![branch_ref(name)],
            Vec::new(),
        )?),
        Operation::CreateTag { name, .. } | Operation::DeleteTag { name } => {
            Some(refs_before(&repository, vec![tag_ref(name)], Vec::new())?)
        }
        Operation::DeleteBranch { name, .. } => Some(refs_before(
            &repository,
            vec![branch_ref(name)],
            vec![
                format!("branch.{name}.remote"),
                format!("branch.{name}.merge"),
            ],
        )?),
        Operation::RenameBranch { old, new } => Some(Before::RenameBranch {
            old: old.clone(),
            new: new.clone(),
        }),
        Operation::Discard { tracked, untracked } => files_before(
            &repository,
            &location.workdir,
            tracked.iter().chain(untracked),
        )?,
        Operation::ApplyPatch {
            kind: PatchKind::Discard,
            path,
            ..
        } => files_before(&repository, &location.workdir, [path])?,
        Operation::IgnorePath { .. } => {
            let gitignore = String::from(".gitignore");
            files_before(&repository, &location.workdir, [&gitignore])?
        }
        Operation::StashPush { .. } => Some(Before::StashPush {
            top: optional_ref(&repository, "refs/stash")?,
        }),
        Operation::StashDrop { index, .. } => stash_entries(&mut repository)?
            .into_iter()
            .nth(*index)
            .map(|(oid, message)| Before::StashDrop { oid, message }),
        Operation::AddRemote { name, .. }
        | Operation::RemoveRemote { name }
        | Operation::SetRemoteUrl { name, .. } => Some(Before::Remote {
            name: name.clone(),
            url: remote_url(&repository, name)?,
        }),
        Operation::SetLocalConfig(pairs) => Some(Before::Config(
            pairs
                .iter()
                .map(|(key, _)| Ok((key.clone(), local_config_value(&repository, key)?)))
                .collect::<Result<_, GitError>>()?,
        )),
        _ => None,
    };
    Ok(before.map(|before| PendingUndo {
        label: operation.label(),
        before,
    }))
}

/// Whether no merge, rebase, cherry-pick or revert is in progress.
pub fn sequence_finished(workdir: &Path) -> Result<bool, GitError> {
    Ok(Repository::open(workdir)?.state() == RepositoryState::Clean)
}

impl PendingUndo {
    /// Compares the repository with the captured state; `None` when the
    /// operation changed nothing.
    pub fn finish(self, location: &RepoLocation) -> Result<Option<UndoEntry>, GitError> {
        let mut repository = Repository::open(&location.workdir)?;
        let change = match self.before {
            Before::Head { mode, branch, oid } => match head_position(&repository)? {
                (current, Some(after)) if current == branch && Some(after) != oid => {
                    Some(Change::Head {
                        mode,
                        branch,
                        before: oid,
                        after,
                    })
                }
                _ => None,
            },
            Before::HardReset { branch, oid, saved } => match head_position(&repository)? {
                (current, Some(after))
                    if current == branch && (after != oid || saved.is_some()) =>
                {
                    Some(Change::HardReset {
                        branch,
                        before: oid,
                        after,
                        saved,
                    })
                }
                _ => None,
            },
            Before::Checkout { target, branches } => match head_target(&repository)? {
                Some(after) => {
                    let mut created = Vec::new();
                    for (name, oid) in local_branches(&repository)? {
                        if !branches.contains_key(&name) {
                            let upstream = branch_upstream(&repository, &name)?;
                            created.push(CreatedBranch {
                                name,
                                oid,
                                upstream,
                            });
                        }
                    }
                    (after != target || !created.is_empty()).then_some(Change::Checkout {
                        before: target,
                        after,
                        created,
                    })
                }
                None => None,
            },
            Before::Refs { refs, config } => {
                let refs = refs
                    .into_iter()
                    .map(|(name, before)| {
                        let after = optional_ref(&repository, &name)?;
                        Ok(RefChange {
                            name,
                            before,
                            after,
                        })
                    })
                    .collect::<Result<Vec<_>, GitError>>()?;
                let config = config_changes(&repository, config)?;
                let changed = refs.iter().any(|change| change.before != change.after)
                    || config.iter().any(|change| change.before != change.after);
                changed.then_some(Change::Refs { refs, config })
            }
            Before::RenameBranch { old, new } => {
                let renamed = optional_ref(&repository, &branch_ref(&new))?.is_some()
                    && optional_ref(&repository, &branch_ref(&old))?.is_none();
                renamed.then_some(Change::RenameBranch { old, new })
            }
            Before::Files(files) => {
                let mut changes = Vec::new();
                for (path, before) in files {
                    let Some(after) =
                        file_state(&repository, &location.workdir, &path, Capture::Store)?
                    else {
                        return Ok(None);
                    };
                    changes.push(FileChange {
                        path,
                        before,
                        after,
                    });
                }
                changes
                    .iter()
                    .any(|change| change.before != change.after)
                    .then_some(Change::Files(changes))
            }
            Before::StashPush { top } => match optional_ref(&repository, "refs/stash")? {
                Some(oid) if Some(oid) != top => Some(Change::StashPush { oid }),
                _ => None,
            },
            Before::StashDrop { oid, message } => {
                let dropped = !stash_entries(&mut repository)?
                    .iter()
                    .any(|(entry, _)| *entry == oid);
                dropped.then_some(Change::StashDrop { oid, message })
            }
            Before::Remote { name, url } => {
                let after = remote_url(&repository, &name)?;
                (after != url).then_some(Change::Remote {
                    name,
                    before: url,
                    after,
                })
            }
            Before::Config(values) => {
                let changes = config_changes(&repository, values)?;
                changes
                    .iter()
                    .any(|change| change.before != change.after)
                    .then_some(Change::Config(changes))
            }
        };
        Ok(change.map(|change| UndoEntry {
            label: self.label,
            change,
        }))
    }
}

impl UndoEntry {
    pub fn label(&self) -> &str {
        &self.label
    }

    pub fn moves_head(&self) -> bool {
        matches!(self.change, Change::Head { .. } | Change::HardReset { .. })
    }

    pub fn can_redo(&self) -> bool {
        !matches!(self.change, Change::StashPush { .. })
    }

    pub(crate) fn undo(
        &self,
        git: &GitCli,
        location: &RepoLocation,
        context: &ExecContext,
    ) -> Result<(), GitError> {
        self.apply(git, location, context, Direction::Undo)
    }

    pub(crate) fn redo(
        &self,
        git: &GitCli,
        location: &RepoLocation,
        context: &ExecContext,
    ) -> Result<(), GitError> {
        self.apply(git, location, context, Direction::Redo)
    }

    fn stale(&self, direction: Direction) -> GitError {
        let verb = match direction {
            Direction::Undo => "undo",
            Direction::Redo => "redo",
        };
        GitError::Invalid(format!(
            "The repository changed since “{}”, so Ryft can't {verb} it.",
            self.label
        ))
    }

    fn apply(
        &self,
        git: &GitCli,
        location: &RepoLocation,
        context: &ExecContext,
        direction: Direction,
    ) -> Result<(), GitError> {
        let mut repository = Repository::open(&location.workdir)?;
        let require = |condition: bool| {
            if condition {
                Ok(())
            } else {
                Err(self.stale(direction))
            }
        };
        let run = |args: &[&str]| run_git(git, location, context, args).map(drop);
        match &self.change {
            Change::Head {
                mode,
                branch,
                before,
                after,
            } => {
                let (expected, target) = direction.sides(*before, Some(*after));
                require(head_position(&repository)? == (branch.clone(), expected))?;
                match (target, branch) {
                    (Some(target), Some(branch)) if expected.is_none() => {
                        run(&["update-ref", &branch_ref(branch), &target.to_string(), ""])
                    }
                    (Some(target), _) => run(&["reset", "-q", mode.flag(), &target.to_string()]),
                    (None, Some(branch)) => {
                        run(&["update-ref", "-d", &branch_ref(branch), &after.to_string()])
                    }
                    (None, None) => Err(self.stale(direction)),
                }
            }
            Change::HardReset {
                branch,
                before,
                after,
                saved,
            } => {
                let (expected, target) = direction.sides(*before, *after);
                require(head_position(&repository)? == (branch.clone(), Some(expected)))?;
                if direction == Direction::Undo {
                    require(!has_tracked_changes(&repository)?)?;
                }
                run(&["reset", "-q", "--hard", &target.to_string()])?;
                match saved {
                    Some(saved) if direction == Direction::Undo => {
                        run(&["stash", "apply", "--index", &saved.to_string()])
                    }
                    _ => Ok(()),
                }
            }
            Change::Checkout {
                before,
                after,
                created,
            } => {
                let (expected, target) = direction.sides(before, after);
                require(head_target(&repository)?.as_ref() == Some(expected))?;
                match direction {
                    Direction::Undo => {
                        switch_to(&run, target)?;
                        for branch in created {
                            if optional_ref(&repository, &branch_ref(&branch.name))?
                                == Some(branch.oid)
                            {
                                run(&["branch", "-D", &branch.name])?;
                            }
                        }
                        Ok(())
                    }
                    Direction::Redo => {
                        for branch in created {
                            run(&["branch", &branch.name, &branch.oid.to_string()])?;
                            if let Some(upstream) = &branch.upstream {
                                let flag = format!("--set-upstream-to={upstream}");
                                if let Err(error) = run(&["branch", &flag, &branch.name]) {
                                    tracing::warn!(
                                        "couldn't restore the upstream of {}: {error}",
                                        branch.name
                                    );
                                }
                            }
                        }
                        switch_to(&run, target)
                    }
                }
            }
            Change::Refs { refs, config } => {
                for change in refs {
                    let (expected, _) = direction.sides(change.before, change.after);
                    require(optional_ref(&repository, &change.name)? == expected)?;
                }
                for change in config {
                    let (expected, _) = direction.sides(&change.before, &change.after);
                    require(local_config_value(&repository, &change.key)? == *expected)?;
                }
                for change in refs {
                    match direction.sides(change.before, change.after) {
                        (expected, Some(target)) => run(&[
                            "update-ref",
                            &change.name,
                            &target.to_string(),
                            &expected.map(|oid| oid.to_string()).unwrap_or_default(),
                        ])?,
                        (Some(expected), None) => {
                            run(&["update-ref", "-d", &change.name, &expected.to_string()])?
                        }
                        (None, None) => {}
                    }
                }
                for change in config {
                    let (expected, target) = direction.sides(&change.before, &change.after);
                    set_config(&run, &change.key, expected.is_some(), target.as_deref())?;
                }
                Ok(())
            }
            Change::RenameBranch { old, new } => {
                let (from, to) = direction.sides(old, new);
                require(
                    optional_ref(&repository, &branch_ref(from))?.is_some()
                        && optional_ref(&repository, &branch_ref(to))?.is_none(),
                )?;
                run(&["branch", "-m", from, to])
            }
            Change::Files(changes) => {
                for change in changes {
                    let (expected, _) = direction.sides(change.before, change.after);
                    let current =
                        file_state(&repository, &location.workdir, &change.path, Capture::Hash)?;
                    require(current == Some(expected))?;
                }
                for change in changes {
                    let (_, target) = direction.sides(change.before, change.after);
                    write_file_state(&repository, &location.workdir, &change.path, target)?;
                }
                Ok(())
            }
            Change::StashPush { oid } => match direction {
                Direction::Undo => {
                    require(optional_ref(&repository, "refs/stash")? == Some(*oid))?;
                    run(&["stash", "pop", "--index", "stash@{0}"])
                }
                Direction::Redo => Err(GitError::Invalid(format!(
                    "Ryft can't redo “{}”.",
                    self.label
                ))),
            },
            Change::StashDrop { oid, message } => {
                let index = stash_entries(&mut repository)?
                    .iter()
                    .position(|(entry, _)| entry == oid);
                match direction {
                    Direction::Undo => {
                        require(index.is_none())?;
                        run(&["stash", "store", "-m", message, &oid.to_string()])
                    }
                    Direction::Redo => {
                        let Some(index) = index else {
                            return Err(self.stale(direction));
                        };
                        run(&["stash", "drop", &format!("stash@{{{index}}}")])
                    }
                }
            }
            Change::Remote {
                name,
                before,
                after,
            } => {
                let (expected, target) = direction.sides(before, after);
                let current = remote_url(&repository, name)?;
                require(current == *expected)?;
                match (current, target) {
                    (_, None) => run(&["remote", "remove", name]),
                    (None, Some(target)) => run(&["remote", "add", name, target]),
                    (Some(_), Some(target)) => run(&["remote", "set-url", name, target]),
                }
            }
            Change::Config(changes) => {
                for change in changes {
                    let (expected, _) = direction.sides(&change.before, &change.after);
                    require(local_config_value(&repository, &change.key)? == *expected)?;
                }
                for change in changes {
                    let (expected, target) = direction.sides(&change.before, &change.after);
                    set_config(&run, &change.key, expected.is_some(), target.as_deref())?;
                }
                Ok(())
            }
        }
    }
}

fn run_git(
    git: &GitCli,
    location: &RepoLocation,
    context: &ExecContext,
    args: &[&str],
) -> Result<String, GitError> {
    let arguments: Vec<&OsStr> = args.iter().map(OsStr::new).collect();
    let output = git.run(
        &location.workdir,
        &arguments,
        context,
        RunOptions::default(),
    )?;
    Ok(output.stdout)
}

fn switch_to(
    run: &impl Fn(&[&str]) -> Result<(), GitError>,
    target: &HeadTarget,
) -> Result<(), GitError> {
    match target {
        HeadTarget::Branch(name) => run(&["switch", name]),
        HeadTarget::Detached(oid) => run(&["switch", "--detach", &oid.to_string()]),
    }
}

fn set_config(
    run: &impl Fn(&[&str]) -> Result<(), GitError>,
    key: &str,
    currently_set: bool,
    value: Option<&str>,
) -> Result<(), GitError> {
    match value {
        Some(value) => run(&["config", "--local", key, value]),
        None if currently_set => run(&["config", "--local", "--unset", key]),
        None => Ok(()),
    }
}

fn branch_ref(name: &str) -> String {
    format!("refs/heads/{name}")
}

fn tag_ref(name: &str) -> String {
    format!("refs/tags/{name}")
}

fn is_missing(error: &git2::Error) -> bool {
    matches!(error.code(), ErrorCode::NotFound | ErrorCode::InvalidSpec)
}

/// The raw target of `name`, never peeled; `None` when it doesn't exist.
fn optional_ref(repository: &Repository, name: &str) -> Result<Option<Oid>, GitError> {
    match repository.refname_to_id(name) {
        Ok(oid) => Ok(Some(oid)),
        Err(error) if is_missing(&error) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// HEAD's branch (`None` when detached) and commit (`None` when unborn).
fn head_position(repository: &Repository) -> Result<(Option<String>, Option<Oid>), GitError> {
    let head = repository.find_reference("HEAD")?;
    match head.symbolic_target()? {
        Some(target) => Ok((
            target.strip_prefix("refs/heads/").map(str::to_string),
            optional_ref(repository, target)?,
        )),
        None => Ok((None, head.target())),
    }
}

fn head_target(repository: &Repository) -> Result<Option<HeadTarget>, GitError> {
    Ok(match head_position(repository)? {
        (_, None) => None,
        (Some(branch), Some(_)) => Some(HeadTarget::Branch(branch)),
        (None, Some(oid)) => Some(HeadTarget::Detached(oid)),
    })
}

fn head_before(repository: &Repository, mode: HeadMode) -> Result<Option<Before>, GitError> {
    let (branch, oid) = head_position(repository)?;
    let undoable = oid.is_some() || (mode == HeadMode::Soft && branch.is_some());
    Ok(undoable.then_some(Before::Head { mode, branch, oid }))
}

fn local_branches(repository: &Repository) -> Result<BTreeMap<String, Oid>, GitError> {
    let mut branches = BTreeMap::new();
    for reference in repository.references()? {
        let reference = reference?;
        if let (Some(name), Some(oid)) = (
            reference
                .name_bytes()
                .strip_prefix(b"refs/heads/")
                .and_then(|name| std::str::from_utf8(name).ok()),
            reference.target(),
        ) {
            branches.insert(name.to_string(), oid);
        }
    }
    Ok(branches)
}

fn branch_upstream(repository: &Repository, name: &str) -> Result<Option<String>, GitError> {
    let remote = local_config_value(repository, &format!("branch.{name}.remote"))?;
    let merge = local_config_value(repository, &format!("branch.{name}.merge"))?;
    Ok(match (remote, merge) {
        (Some(remote), Some(merge)) => {
            let branch = merge.strip_prefix("refs/heads/").unwrap_or(&merge);
            Some(format!("{remote}/{branch}"))
        }
        _ => None,
    })
}

fn local_config_value(repository: &Repository, key: &str) -> Result<Option<String>, GitError> {
    let config = repository.config()?.open_level(ConfigLevel::Local)?;
    match config.get_string(key) {
        Ok(value) => Ok(Some(value)),
        Err(error) if is_missing(&error) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn config_changes(
    repository: &Repository,
    values: Vec<(String, Option<String>)>,
) -> Result<Vec<ConfigChange>, GitError> {
    values
        .into_iter()
        .map(|(key, before)| {
            let after = local_config_value(repository, &key)?;
            Ok(ConfigChange { key, before, after })
        })
        .collect()
}

fn refs_before(
    repository: &Repository,
    names: Vec<String>,
    config_keys: Vec<String>,
) -> Result<Before, GitError> {
    let refs = names
        .into_iter()
        .map(|name| {
            let oid = optional_ref(repository, &name)?;
            Ok((name, oid))
        })
        .collect::<Result<_, GitError>>()?;
    let config = config_keys
        .into_iter()
        .map(|key| {
            let value = local_config_value(repository, &key)?;
            Ok((key, value))
        })
        .collect::<Result<_, GitError>>()?;
    Ok(Before::Refs { refs, config })
}

fn remote_url(repository: &Repository, name: &str) -> Result<Option<String>, GitError> {
    let exists = repository
        .remotes()?
        .iter_bytes()
        .any(|remote| remote == name.as_bytes());
    if !exists {
        return Ok(None);
    }
    Ok(Some(repository.find_remote(name)?.url()?.to_string()))
}

/// Stash entries from `stash@{0}` down, with their reflog messages.
fn stash_entries(repository: &mut Repository) -> Result<Vec<(Oid, String)>, GitError> {
    let mut entries = Vec::new();
    repository.stash_foreach(|_, message, oid| {
        entries.push((*oid, message.to_string()));
        true
    })?;
    Ok(entries)
}

fn has_tracked_changes(repository: &Repository) -> Result<bool, GitError> {
    let mut options = StatusOptions::new();
    options.include_untracked(false).include_ignored(false);
    Ok(!repository.statuses(Some(&mut options))?.is_empty())
}

fn files_before<'a>(
    repository: &Repository,
    workdir: &Path,
    paths: impl IntoIterator<Item = &'a String>,
) -> Result<Option<Before>, GitError> {
    let mut files = Vec::new();
    for path in paths {
        let Some(state) = file_state(repository, workdir, path, Capture::Store)? else {
            return Ok(None);
        };
        files.push((path.clone(), state));
    }
    Ok(Some(Before::Files(files)))
}

/// The file at `path`: `Some(None)` when absent, `None` when it can't be
/// saved (a directory or a file over 256 MiB).
fn file_state(
    repository: &Repository,
    workdir: &Path,
    path: &str,
    capture: Capture,
) -> Result<Option<Option<SavedFile>>, GitError> {
    let full = workdir.join(path);
    let metadata = match fs::symlink_metadata(&full) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Some(None)),
        Err(error) => return Err(error.into()),
    };
    let (bytes, kind) = if metadata.file_type().is_symlink() {
        (
            fs::read_link(&full)?.into_os_string().into_encoded_bytes(),
            FileKind::Symlink,
        )
    } else if metadata.is_file() && metadata.len() <= MAX_SAVED_FILE_BYTES {
        let executable = is_executable(&metadata);
        (fs::read(&full)?, FileKind::Regular { executable })
    } else {
        return Ok(None);
    };
    let blob = match capture {
        Capture::Store => repository.blob(&bytes)?,
        Capture::Hash => Oid::hash_object(ObjectType::Blob, &bytes)?,
    };
    Ok(Some(Some(SavedFile { blob, kind })))
}

fn write_file_state(
    repository: &Repository,
    workdir: &Path,
    path: &str,
    state: Option<SavedFile>,
) -> Result<(), GitError> {
    let full = workdir.join(path);
    match fs::remove_file(&full) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let Some(saved) = state else {
        return Ok(());
    };
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent)?;
    }
    let blob = repository.find_blob(saved.blob)?;
    match saved.kind {
        FileKind::Regular { executable } => {
            fs::write(&full, blob.content())?;
            set_executable(&full, executable)?;
        }
        FileKind::Symlink => write_symlink(&full, blob.content())?,
    }
    Ok(())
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

fn set_executable(path: &Path, executable: bool) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if executable { 0o755 } else { 0o644 };
        fs::set_permissions(path, fs::Permissions::from_mode(mode))
    }
    #[cfg(not(unix))]
    {
        let _ = (path, executable);
        Ok(())
    }
}

fn write_symlink(path: &Path, target: &[u8]) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        std::os::unix::fs::symlink(OsStr::from_bytes(target), path)
    }
    #[cfg(not(unix))]
    {
        fs::write(path, target)
    }
}
