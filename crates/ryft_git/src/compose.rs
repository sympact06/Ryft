use std::{
    ffi::OsStr,
    fmt::Write as _,
    fs::{self, File, OpenOptions},
    ops::Range,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use git2::{Delta, DiffFindOptions, FileMode, Repository};
use serde::Deserialize;

use crate::{
    CommandError, CommandErrorKind, CommandOutput, ExecContext, GitCli, GitError, Oid, ParsedPatch,
    RepoLocation, RunOptions,
    diff::{AI_EVIDENCE_LIMIT_REASON, ai_patches, staged_ai_index},
    parse_patch, partial_patch,
};

const MAX_EVIDENCE_BYTES: usize = 512 * 1024;
const MAX_UNITS: usize = 256;
const MAX_GROUPS: usize = 8;
const STALE: &str = "The branch or staged changes changed. Compose again.";
const TOO_MANY_CHANGES: &str =
    "Too many staged changes to compose at once. Unstage some files or hunks and try again.";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComposeSnapshot {
    branch_ref: String,
    head: Oid,
    index_digest: Oid,
    units: Vec<ComposeUnit>,
    files: Vec<ComposeFile>,
    workdir: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComposeUnit {
    pub id: u32,
    pub path: String,
    pub hunk_index: Option<usize>,
    file: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ComposeFile {
    patch: String,
    /// What the provider and the user see instead of the patch: for a Git
    /// LFS file, its sizes rather than its pointer.
    summary: Option<String>,
    parsed: Option<ParsedPatch>,
    units: Range<usize>,
}

impl ComposeSnapshot {
    pub fn units(&self) -> &[ComposeUnit] {
        &self.units
    }

    pub fn unit_patch(&self, id: u32) -> Option<String> {
        let unit = self.units.get(id.checked_sub(1)? as usize)?;
        let file = &self.files[unit.file];
        if let Some(summary) = &file.summary {
            return Some(summary.clone());
        }
        match (&file.parsed, unit.hunk_index) {
            (Some(parsed), Some(index)) => {
                String::from_utf8(partial_patch(parsed, false, |hunk, _| hunk == index)?).ok()
            }
            _ => Some(file.patch.clone()),
        }
    }

    pub fn evidence(&self) -> Result<String, GitError> {
        let patch_bytes: usize = self.files.iter().map(|file| file.patch.len()).sum();
        let mut output = String::with_capacity(patch_bytes + self.units.len() * 24);
        for file in &self.files {
            let units = &self.units[file.units.clone()];
            if let Some(first) = units.first() {
                write!(output, "Units for {:?}: ", first.path)
                    .map_err(|_| blocked("Cannot render staged units."))?;
            }
            for unit in units {
                if let Some(hunk) = unit.hunk_index {
                    write!(output, "{} (hunk {}) ", unit.id, hunk + 1)
                        .map_err(|_| blocked("Cannot render staged units."))?;
                } else {
                    write!(output, "{} (whole file) ", unit.id)
                        .map_err(|_| blocked("Cannot render staged units."))?;
                }
            }
            output.push('\n');
            output.push_str(file.summary.as_ref().unwrap_or(&file.patch));
            if output.len() > MAX_EVIDENCE_BYTES {
                return Err(blocked(TOO_MANY_CHANGES));
            }
        }
        Ok(output)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComposeGroup {
    pub title: String,
    pub body: String,
    pub unit_ids: Vec<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComposePlan {
    pub snapshot: Arc<ComposeSnapshot>,
    pub groups: Vec<ComposeGroup>,
}

impl ComposePlan {
    pub fn parse(snapshot: Arc<ComposeSnapshot>, text: &str) -> Result<Self, GitError> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Reply {
            groups: Vec<ComposeGroup>,
        }
        let reply: Reply = serde_json::from_str(text)
            .map_err(|_| blocked("The provider did not return a valid commit partition."))?;
        if reply.groups.is_empty() {
            return Err(blocked(
                "The provider did not find a useful split. Use the normal commit form to make one commit.",
            ));
        }
        let plan = Self {
            snapshot,
            groups: reply
                .groups
                .into_iter()
                .map(|mut group| {
                    if message_valid(&group) {
                        group.title = group.title.trim().to_owned();
                        group.body = group.body.trim().to_owned();
                    }
                    group
                })
                .collect(),
        };
        plan.validate()?;
        Ok(plan)
    }

    pub fn validate(&self) -> Result<(), GitError> {
        if !(2..=MAX_GROUPS).contains(&self.groups.len()) {
            return Err(blocked("A commit plan needs between two and eight groups."));
        }
        let mut seen = [false; MAX_UNITS];
        let count = self.snapshot.units.len();
        if !(2..=MAX_UNITS).contains(&count) {
            return Err(blocked(format!(
                "A commit plan needs between two and {MAX_UNITS} staged units.",
            )));
        }
        for group in &self.groups {
            if group.unit_ids.is_empty() || !message_valid(group) {
                return Err(blocked(
                    "Every commit needs a valid message and at least one staged unit.",
                ));
            }
            for id in &group.unit_ids {
                if *id == 0 || *id as usize > count {
                    return Err(blocked("The commit plan contains an unknown staged unit."));
                }
                if std::mem::replace(&mut seen[(*id - 1) as usize], true) {
                    return Err(blocked("The same staged unit appears more than once."));
                }
            }
        }
        if seen[..count].contains(&false) {
            return Err(blocked(
                "The commit plan does not include all staged units.",
            ));
        }
        Ok(())
    }
}

fn message_valid(group: &ComposeGroup) -> bool {
    !group.title.trim().is_empty()
        && group.title.trim().chars().take(121).count() <= 120
        && !group
            .title
            .chars()
            .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
        && group.body.trim().len() <= 4096
        && !group
            .body
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\t'))
}

pub fn compose_snapshot(
    git: &GitCli,
    location: &RepoLocation,
) -> Result<ComposeSnapshot, GitError> {
    let context = ExecContext::default();
    check_format(git, location, &context)?;
    let repository = Repository::open(&location.workdir)?;
    let config = repository.config()?;
    for (key, name) in [
        ("core.sparseCheckout", "sparse checkouts"),
        ("index.sparse", "sparse indexes"),
        ("core.splitIndex", "split indexes"),
    ] {
        if config.get_bool(key).unwrap_or(false) {
            return Err(blocked(format!("Compose Commits does not support {name}.")));
        }
    }
    if !run(
        git,
        &location.workdir,
        &context,
        &["rev-parse", "--shared-index-path"],
        None,
        None,
    )?
    .stdout
    .trim()
    .is_empty()
    {
        return Err(blocked("Compose Commits does not support a split index."));
    }
    let (index, head, stamp) = staged_ai_index(&repository)?;
    let head =
        head.ok_or_else(|| blocked("Make an initial commit before using Compose Commits."))?;
    let branch_ref = current_branch(&repository)?;
    let mut diff = repository.diff_tree_to_index(Some(&head.tree()?), Some(&index), None)?;
    diff.find_similar(Some(DiffFindOptions::new().renames(true)))?;
    let mut summaries = Vec::with_capacity(diff.deltas().len());
    for delta in diff.deltas() {
        let old = delta.old_file();
        let new = delta.new_file();
        if !matches!(
            delta.status(),
            Delta::Added | Delta::Deleted | Delta::Modified
        ) || (delta.status() == Delta::Modified && old.mode() != new.mode())
            || [old, new].into_iter().any(|file| {
                !file.id().is_zero()
                    && !matches!(file.mode(), FileMode::Blob | FileMode::BlobExecutable)
            })
        {
            return Err(blocked(
                "Compose Commits cannot include renames, mode changes, symlinks or submodules.",
            ));
        }
        summaries.push(lfs_summary(&repository, &delta)?);
    }
    let patches = ai_patches(&repository, &diff, MAX_EVIDENCE_BYTES)?;
    if !patches.omitted.is_empty() {
        if let Some((path, reason)) = patches
            .omitted
            .iter()
            .find(|(_, reason)| *reason != AI_EVIDENCE_LIMIT_REASON)
        {
            return Err(blocked(format!("Unstage {path} ({reason}) and try again.")));
        }
        return Err(blocked(TOO_MANY_CHANGES));
    }
    let mut units = Vec::new();
    let mut files = Vec::with_capacity(patches.patches.len());
    for ((delta, patch), summary) in diff.deltas().zip(patches.patches).zip(summaries) {
        // Hunks of an LFS pointer aren't pointers, so an LFS file is one unit.
        let parsed = (delta.status() == Delta::Modified && summary.is_none())
            .then(|| parse_patch(patch.text.as_bytes()));
        let count = parsed.as_ref().map_or(1, |patch| patch.hunks.len());
        let start = units.len();
        if units.len() + count > MAX_UNITS {
            return Err(blocked(TOO_MANY_CHANGES));
        }
        for index in 0..count {
            units.push(ComposeUnit {
                id: units.len() as u32 + 1,
                path: patch.path.clone(),
                hunk_index: parsed.as_ref().map(|_| index),
                file: files.len(),
            });
        }
        files.push(ComposeFile {
            patch: patch.text,
            summary,
            parsed,
            units: start..units.len(),
        });
    }
    if units.len() < 2 {
        return Err(blocked(
            "Stage at least two independent hunks or files to compose commits.",
        ));
    }
    Ok(ComposeSnapshot {
        branch_ref,
        head: head.id(),
        index_digest: stamp.index_digest,
        units,
        files,
        workdir: location.workdir.clone(),
    })
}

/// The line that stands in for a Git LFS file's patch, or `None` for a file
/// outside LFS. A file marked for LFS whose content isn't a pointer, such as
/// one staged without `git-lfs` or moving into LFS, blocks composing.
fn lfs_summary(
    repository: &Repository,
    delta: &git2::DiffDelta<'_>,
) -> Result<Option<String>, GitError> {
    let file = match delta.status() {
        Delta::Deleted => delta.old_file(),
        _ => delta.new_file(),
    };
    let path = String::from_utf8_lossy(file.path_bytes().unwrap_or_default());
    let mut marked = crate::status::is_lfs(repository, &path);
    let mut sizes = [None, None];
    for (size, side) in sizes.iter_mut().zip([delta.old_file(), delta.new_file()]) {
        if side.id().is_zero() {
            continue;
        }
        let blob = repository.find_blob(side.id())?;
        marked |= blob
            .content()
            .starts_with(b"version https://git-lfs.github.com/spec/");
        *size = Some(crate::restore::lfs_pointer(blob.content()).map(|(_, size)| size));
    }
    if !marked {
        return Ok(None);
    }
    let change = match sizes {
        [Some(Some(old)), Some(Some(new))] => format!("changed, {old} → {new} bytes"),
        [None, Some(Some(new))] => format!("added, {new} bytes"),
        [Some(Some(old)), None] => format!("deleted, was {old} bytes"),
        _ => {
            return Err(blocked(format!(
                "Compose Commits cannot include {path}: it is marked for Git LFS but isn't stored as an LFS pointer. Commit it with the normal commit form."
            )));
        }
    };
    Ok(Some(format!("Git LFS file {path:?}: {change}\n")))
}

fn current_branch(repository: &Repository) -> Result<String, GitError> {
    let head = repository.find_reference("HEAD")?;
    let branch = head
        .symbolic_target()?
        .filter(|target| target.starts_with("refs/heads/"))
        .ok_or_else(|| blocked("Check out a local branch before using Compose Commits."))?;
    if repository.find_reference(branch)?.target().is_none() {
        return Err(blocked(
            "Compose Commits needs a direct local branch reference.",
        ));
    }
    Ok(branch.to_owned())
}

fn check_format(
    git: &GitCli,
    location: &RepoLocation,
    context: &ExecContext,
) -> Result<(), GitError> {
    if !git.supports_compose() {
        return Err(blocked("Compose Commits requires Git 2.50 or newer."));
    }
    if run(
        git,
        &location.workdir,
        context,
        &["rev-parse", "--show-ref-format"],
        None,
        None,
    )?
    .stdout
    .trim()
        != "files"
    {
        return Err(blocked(
            "Compose Commits requires Git’s files reference format.",
        ));
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComposedCommit {
    pub oid: Oid,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComposeOutcome {
    pub commits: Vec<ComposedCommit>,
    pub warning: Option<String>,
}

pub fn run_compose(
    git: &GitCli,
    location: &RepoLocation,
    context: &ExecContext,
    plan: &ComposePlan,
    cancel: Option<Arc<AtomicBool>>,
) -> Result<ComposeOutcome, GitError> {
    plan.validate()?;
    let mut context = context.clone();
    context.env.retain(|(name, _)| {
        !matches!(
            name.as_str(),
            "GIT_DIR" | "GIT_COMMON_DIR" | "GIT_WORK_TREE" | "GIT_INDEX_FILE" | "GIT_NAMESPACE"
        )
    });
    check_format(git, location, &context)?;
    ensure_current(location, &plan.snapshot)?;
    check_cancel(&cancel)?;
    let git_dir = &location.git_dir;
    let mut commit_context = context.clone();
    commit_context
        .config_overrides
        .extend(commit_settings(git, location, &context)?);
    let temp = tempfile::Builder::new().prefix("ryft-compose-").tempdir()?;
    // Git gets the path as the system reports it: the canonical form on
    // Windows (`\\?\C:\…`) is not one Git accepts in arguments or variables.
    let directory = temp.path().to_path_buf();
    if directory
        .canonicalize()?
        .starts_with(location.workdir.canonicalize()?)
    {
        return Err(blocked(
            "Ryft needs a temporary directory outside the repository.",
        ));
    }
    let original = directory.join("original-index");
    fs::copy(git_dir.join("index"), &original)?;
    let original_tree = write_tree(
        git,
        &location.workdir,
        &index_context(&context, &original)?,
        &cancel,
    )?;
    let mut trees = Vec::with_capacity(plan.groups.len());
    let starting_tree = Repository::open(&location.workdir)?
        .find_commit(plan.snapshot.head)?
        .tree_id();
    let mut previous = starting_tree;
    let initial = plan.snapshot.head.to_string();
    let mut collected = [false; MAX_UNITS];
    for (index, group) in plan.groups.iter().enumerate() {
        check_cancel(&cancel)?;
        for id in &group.unit_ids {
            collected[(*id - 1) as usize] = true;
        }
        let scratch_index = directory.join(format!("prefix-{index}"));
        let index_context = index_context(&context, &scratch_index)?;
        run(
            git,
            &location.workdir,
            &index_context,
            &["read-tree", &initial],
            None,
            cancel.clone(),
        )?;
        let patch = prefix_patch(&plan.snapshot, &collected)?;
        run(
            git,
            &location.workdir,
            &index_context,
            &["apply", "--cached", "--recount", "--whitespace=nowarn"],
            Some(patch),
            cancel.clone(),
        )?;
        let tree = write_tree(git, &location.workdir, &index_context, &cancel)?;
        if tree == previous {
            return Err(blocked("A proposed commit would not change the tree."));
        }
        trees.push(tree);
        previous = tree;
    }
    if previous != original_tree {
        return Err(blocked(
            "The proposed series does not reproduce the staged tree.",
        ));
    }
    let scratch = directory.join(
        directory
            .file_name()
            .ok_or_else(|| blocked("Cannot name the scratch worktree."))?,
    );
    let scratch_arg = scratch
        .to_str()
        .ok_or_else(|| blocked("The scratch worktree path is not UTF-8."))?;
    check_cancel(&cancel)?;
    // Git 2.36+ copies the source worktree's `config.worktree`, without
    // `core.worktree`, so hooks and signing settings match in the scratch.
    if let Err(error) = run(
        git,
        &location.workdir,
        &context,
        &[
            "worktree",
            "add",
            "--detach",
            "--no-checkout",
            scratch_arg,
            &initial,
        ],
        None,
        None,
    ) {
        if scratch.exists() {
            let cleanup = run(
                git,
                &location.workdir,
                &context,
                &["worktree", "remove", "--force", scratch_arg],
                None,
                None,
            );
            if cleanup.is_err() {
                let path = temp.keep();
                return Err(blocked(format!(
                    "{error} Scratch worktree kept at {}.",
                    path.display()
                )));
            }
        }
        return Err(error);
    }
    // The scratch checkout writes LFS pointers as they are: smudging would
    // fetch or copy every LFS file in the tree only to commit pointers again.
    // An empty `process` turns off both filter commands; Git then passes
    // content through, which `required` would otherwise reject.
    let mut checkout_context = context.clone();
    checkout_context.config_overrides.extend(
        [
            ("filter.lfs.process", ""),
            ("filter.lfs.smudge", ""),
            ("filter.lfs.required", "false"),
        ]
        .map(|(key, value)| (key.to_owned(), value.to_owned())),
    );
    let result = (|| {
        let scratch_repo = Repository::open(&scratch)?;
        let mut commits = Vec::with_capacity(trees.len());
        let mut parent = plan.snapshot.head;
        for (tree, group) in trees.into_iter().zip(&plan.groups) {
            check_cancel(&cancel)?;
            run(
                git,
                &scratch,
                &checkout_context,
                &["read-tree", "--reset", "-u", &tree.to_string()],
                None,
                cancel.clone(),
            )?;
            let message = if group.body.trim().is_empty() {
                group.title.trim().to_owned()
            } else {
                format!("{}\n\n{}", group.title.trim(), group.body.trim())
            };
            run(
                git,
                &scratch,
                &commit_context,
                &["commit", "-F", "-"],
                Some(message.into_bytes()),
                cancel.clone(),
            )?;
            let commit = scratch_repo.head()?.peel_to_commit()?;
            if commit.parent_count() != 1
                || commit.parent_id(0)? != parent
                || commit.tree_id() != tree
                || write_tree(git, &scratch, &context, &cancel)? != tree
                || !scratch_repo.head_detached()?
            {
                return Err(blocked(
                    "A Git hook changed the planned commit or staged extra content. Nothing was published.",
                ));
            }
            parent = commit.id();
            commits.push(ComposedCommit {
                oid: parent,
                message: String::from_utf8_lossy(commit.message_bytes()).into_owned(),
            });
        }
        let mut result = ComposeOutcome {
            commits,
            warning: None,
        };
        let _index = OwnLock::take(git_dir.join("index.lock"))?;
        let head = OwnLock::take(git_dir.join("HEAD.lock"))?;
        ensure_current(location, &plan.snapshot)?;
        let branch = &plan.snapshot.branch_ref;
        let verified = run(
            git,
            &location.workdir,
            &context,
            &["symbolic-ref", "--no-recurse", "HEAD"],
            None,
            None,
        )
        .is_ok_and(|output| output.stdout.trim_end() == branch);
        if !verified {
            return Err(blocked(STALE));
        }
        check_cancel(&cancel)?;
        // Git locks HEAD itself to add the series to HEAD's reflog, which
        // Recover from Reflog reads. The index lock still blocks a switch,
        // and the update only succeeds from the branch's original tip.
        drop(head);
        let transaction = format!("start\nupdate {branch} {parent} {initial}\nprepare\ncommit\n");
        let published = run(
            git,
            &location.workdir,
            &context,
            &["update-ref", "--stdin", "-m", "Ryft: compose commits"],
            Some(transaction.into_bytes()),
            None,
        );
        let final_tip = scratch_repo
            .find_reference(branch)
            .ok()
            .and_then(|reference| reference.target());
        if final_tip != Some(parent) {
            return if let Err(error) = published {
                match error.command_kind() {
                    Some(CommandErrorKind::Locked) => Err(blocked(STALE)),
                    _ if final_tip != Some(plan.snapshot.head) => Err(blocked(STALE)),
                    _ => Err(error),
                }
            } else {
                result.warning = Some("Git reported success, but the branch tip changed again. Inspect the branch reflog.".into());
                Ok(result)
            };
        }
        if published.is_err() {
            result.warning = Some(
                "The commit series was published, but Git returned a ref-update error.".into(),
            );
        }
        Ok(result)
    })();
    let cleanup = run(
        git,
        &location.workdir,
        &context,
        &["worktree", "remove", "--force", scratch_arg],
        None,
        None,
    );
    if cleanup.is_ok() {
        return result;
    }
    let kept = temp.keep();
    let warning = format!(
        "Ryft could not remove the scratch worktree. It was kept at {}.",
        kept.display()
    );
    match result {
        Ok(mut outcome) => {
            outcome.warning = Some(
                outcome
                    .warning
                    .map_or(warning.clone(), |previous| format!("{previous} {warning}")),
            );
            Ok(outcome)
        }
        Err(error) => Err(blocked(format!("{error} {warning}"))),
    }
}

fn ensure_current(location: &RepoLocation, snapshot: &ComposeSnapshot) -> Result<(), GitError> {
    if location.workdir != snapshot.workdir {
        return Err(blocked(STALE));
    }
    let repository = Repository::open(&location.workdir)?;
    if !current_branch(&repository).is_ok_and(|branch| branch == snapshot.branch_ref) {
        return Err(blocked(STALE));
    }
    let (_, _, stamp) = staged_ai_index(&repository).map_err(|_| blocked(STALE))?;
    if stamp.head != Some(snapshot.head) || stamp.index_digest != snapshot.index_digest {
        return Err(blocked(STALE));
    }
    Ok(())
}

/// The source's effective values for settings Git reads when committing.
/// The detached scratch worktree misses those an `includeIf "onbranch:…"`
/// adds, such as signing, so its commits get them explicitly.
fn commit_settings(
    git: &GitCli,
    location: &RepoLocation,
    context: &ExecContext,
) -> Result<Vec<(String, String)>, GitError> {
    let listed = run(
        git,
        &location.workdir,
        context,
        &["config", "--list", "-z"],
        None,
        None,
    )?;
    Ok(listed
        .stdout
        .split('\0')
        .filter_map(|entry| {
            // A key listed without a value is a boolean set to true.
            let (key, value) = entry.split_once('\n').unwrap_or((entry, "true"));
            let commit_setting = matches!(
                key,
                "user.name"
                    | "user.email"
                    | "user.signingkey"
                    | "commit.gpgsign"
                    | "core.hookspath"
            ) || key.starts_with("gpg.");
            commit_setting.then(|| (key.to_owned(), value.to_owned()))
        })
        .collect())
}

fn prefix_patch(snapshot: &ComposeSnapshot, selected: &[bool]) -> Result<Vec<u8>, GitError> {
    let mut output = Vec::new();
    for file in &snapshot.files {
        let selected = &selected[file.units.clone()];
        if selected.iter().all(|&selected| selected) {
            output.extend_from_slice(file.patch.as_bytes());
        } else if selected.contains(&true)
            && let Some(parsed) = &file.parsed
            && let Some(patch) = partial_patch(parsed, false, |index, _| selected[index])
        {
            output.extend_from_slice(&patch);
        }
    }
    if output.is_empty() {
        return Err(blocked("The proposed commit prefix has no staged changes."));
    }
    Ok(output)
}

fn index_context(context: &ExecContext, path: &Path) -> Result<ExecContext, GitError> {
    let mut context = context.clone();
    let path = path
        .to_str()
        .ok_or_else(|| blocked("The scratch index path is not UTF-8."))?;
    context.env.push(("GIT_INDEX_FILE".into(), path.into()));
    Ok(context)
}

fn write_tree(
    git: &GitCli,
    path: &Path,
    context: &ExecContext,
    cancel: &Option<Arc<AtomicBool>>,
) -> Result<Oid, GitError> {
    let tree = run(git, path, context, &["write-tree"], None, cancel.clone())?;
    Ok(crate::parse_oid(tree.stdout.trim())?)
}

fn run(
    git: &GitCli,
    cwd: &Path,
    context: &ExecContext,
    args: &[&str],
    stdin: Option<Vec<u8>>,
    cancel: Option<Arc<AtomicBool>>,
) -> Result<CommandOutput, GitError> {
    let args = args.iter().map(OsStr::new).collect::<Vec<_>>();
    git.run_isolated(
        cwd,
        &args,
        context,
        RunOptions {
            stdin,
            cancel,
            on_progress: None,
        },
    )
}

fn check_cancel(cancel: &Option<Arc<AtomicBool>>) -> Result<(), GitError> {
    if cancel
        .as_ref()
        .is_some_and(|flag| flag.load(Ordering::Acquire))
    {
        return Err(GitError::Command(CommandError {
            kind: CommandErrorKind::Cancelled,
            summary: "Cancelled".into(),
            stderr: String::new(),
            args: Vec::new(),
        }));
    }
    Ok(())
}

fn blocked(message: impl Into<String>) -> GitError {
    GitError::Invalid(message.into())
}

struct OwnLock {
    file: Option<File>,
    path: PathBuf,
}

impl OwnLock {
    fn take(path: PathBuf) -> Result<Self, GitError> {
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|error| {
                if error.kind() == std::io::ErrorKind::AlreadyExists {
                    blocked(STALE)
                } else {
                    error.into()
                }
            })?;
        Ok(Self {
            file: Some(file),
            path,
        })
    }
}

impl Drop for OwnLock {
    fn drop(&mut self) {
        drop(self.file.take());
        if let Err(error) = fs::remove_file(&self.path) {
            tracing::warn!(
                "could not remove a Compose lock at {}: {error}",
                self.path.display()
            );
        }
    }
}
