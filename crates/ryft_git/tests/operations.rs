use std::sync::{Arc, atomic::AtomicBool};

use ryft_git::{
    ChangeKind, CommandErrorKind, ConflictSide, ExecContext, FilePatch, GitError, HeadState,
    Identity, MergeMode, Operation, OperationOutcome, ParsedPatch, PatchKind, PatchOptions,
    PatchScope, Progress, PullStrategy, ResetMode, RunOptions, SequenceKind, SequenceState,
    StatusEntry, SubmoduleState, SwitchTarget, clone_repository, discover_repository,
    init_repository, load_snapshot, load_status, parse_patch, partial_patch, staged_file_patch,
    test_support::{TestRepo, file_url},
    unstaged_file_patch,
};

fn current_branch(repo: &TestRepo) -> String {
    repo.git(&["branch", "--show-current"])
        .unwrap()
        .trim()
        .to_string()
}

#[test]
fn create_branch_with_and_without_checkout() {
    let repo = base_repo();
    let head = repo.head().unwrap().to_string();
    run(
        &repo,
        Operation::CreateBranch {
            name: "feature/one".into(),
            start: head.clone(),
            checkout: true,
        },
    )
    .unwrap();
    assert_eq!(current_branch(&repo), "feature/one");
    run(
        &repo,
        Operation::CreateBranch {
            name: "feature/two".into(),
            start: "HEAD".into(),
            checkout: false,
        },
    )
    .unwrap();
    assert_eq!(current_branch(&repo), "feature/one");
    let snapshot = load_snapshot(repo.workdir()).unwrap();
    assert!(snapshot.local_branch("feature/two").is_some());
}

#[test]
fn switch_tracks_remote_branches_and_detaches() {
    let repo = base_repo();
    let _remote = repo.bare_remote().unwrap();
    repo.git(&["switch", "-q", "-c", "topic"]).unwrap();
    repo.write("topic.txt", "topic\n").unwrap();
    repo.commit_all("Topic").unwrap();
    repo.git(&["push", "-q", "origin", "topic"]).unwrap();
    repo.git(&["switch", "-q", "main"]).unwrap();
    repo.git(&["branch", "-q", "-D", "topic"]).unwrap();
    repo.git(&["fetch", "-q", "origin"]).unwrap();

    run(
        &repo,
        Operation::Switch(SwitchTarget::Remote {
            remote: "origin".into(),
            branch: "topic".into(),
        }),
    )
    .unwrap();
    let snapshot = load_snapshot(repo.workdir()).unwrap();
    match &snapshot.head {
        HeadState::Branch { name, upstream, .. } => {
            assert_eq!(name, "topic");
            let upstream = upstream.as_ref().unwrap();
            assert_eq!(
                (upstream.remote.as_str(), upstream.branch.as_str()),
                ("origin", "topic")
            );
        }
        other => panic!("unexpected head {other:?}"),
    }

    let first = repo.git(&["rev-parse", "main"]).unwrap();
    let first = ryft_git::parse_oid(first.trim()).unwrap();
    run(&repo, Operation::Switch(SwitchTarget::Detached(first))).unwrap();
    assert_eq!(
        load_snapshot(repo.workdir()).unwrap().head,
        HeadState::Detached { oid: first }
    );
    run(&repo, Operation::Switch(SwitchTarget::Local("main".into()))).unwrap();
    assert_eq!(current_branch(&repo), "main");
}

#[test]
fn rename_and_delete_branches() {
    let repo = base_repo();
    repo.git(&["branch", "merged"]).unwrap();
    run(
        &repo,
        Operation::RenameBranch {
            old: "merged".into(),
            new: "renamed".into(),
        },
    )
    .unwrap();
    let snapshot = load_snapshot(repo.workdir()).unwrap();
    assert!(snapshot.local_branch("merged").is_none());
    assert!(snapshot.local_branch("renamed").is_some());
    run(
        &repo,
        Operation::DeleteBranch {
            name: "renamed".into(),
            force: false,
            expected: None,
        },
    )
    .unwrap();

    repo.git(&["switch", "-q", "-c", "unmerged"]).unwrap();
    repo.write("extra.txt", "extra\n").unwrap();
    repo.commit_all("Unmerged work").unwrap();
    repo.git(&["switch", "-q", "main"]).unwrap();
    let result = run(
        &repo,
        Operation::DeleteBranch {
            name: "unmerged".into(),
            force: false,
            expected: None,
        },
    );
    assert_eq!(command_kind(result), CommandErrorKind::NotFullyMerged);
    run(
        &repo,
        Operation::DeleteBranch {
            name: "unmerged".into(),
            force: true,
            expected: None,
        },
    )
    .unwrap();
    let snapshot = load_snapshot(repo.workdir()).unwrap();
    assert_eq!(snapshot.local_branches.len(), 1);
}

fn diverging_branches() -> TestRepo {
    let repo = base_repo();
    repo.git(&["switch", "-q", "-c", "other"]).unwrap();
    repo.write("modified.txt", "other side\n").unwrap();
    repo.commit_all("Other").unwrap();
    repo.git(&["switch", "-q", "main"]).unwrap();
    repo
}

#[test]
fn switch_with_conflicting_changes_would_overwrite() {
    let repo = diverging_branches();
    repo.write("modified.txt", "local edit\n").unwrap();
    let result = run(
        &repo,
        Operation::Switch(SwitchTarget::Local("other".into())),
    );
    assert_eq!(command_kind(result), CommandErrorKind::WouldOverwrite);
    assert_eq!(current_branch(&repo), "main");
}

#[test]
fn stash_and_switch_reapplies_or_keeps_the_stash() {
    let repo = diverging_branches();
    repo.write("partial.txt", "a\nb\nc\nlocal\n").unwrap();
    repo.write("untracked.txt", "new\n").unwrap();
    let outcome = run(
        &repo,
        Operation::StashAndSwitch(SwitchTarget::Local("other".into())),
    )
    .unwrap();
    assert_eq!(outcome, OperationOutcome::Done);
    assert_eq!(current_branch(&repo), "other");
    assert_eq!(
        std::fs::read_to_string(repo.workdir().join("partial.txt")).unwrap(),
        "a\nb\nc\nlocal\n"
    );
    assert!(repo.workdir().join("untracked.txt").exists());
    assert!(load_snapshot(repo.workdir()).unwrap().stashes.is_empty());

    run(
        &repo,
        Operation::Discard {
            tracked: vec!["partial.txt".into()],
            untracked: vec!["untracked.txt".into()],
        },
    )
    .unwrap();
    repo.write("modified.txt", "conflicting local edit\n")
        .unwrap();
    let outcome = run(
        &repo,
        Operation::StashAndSwitch(SwitchTarget::Local("main".into())),
    )
    .unwrap();
    assert_eq!(outcome, OperationOutcome::StashPopConflicted);
    assert_eq!(current_branch(&repo), "main");
    let snapshot = load_snapshot(repo.workdir()).unwrap();
    assert_eq!(snapshot.stashes.len(), 1);
    assert!(snapshot.stashes[0].message.contains("Ryft: auto-stash"));
}

fn stash_list(repo: &TestRepo) -> Vec<(ryft_git::Oid, String)> {
    load_snapshot(repo.workdir())
        .unwrap()
        .stashes
        .into_iter()
        .map(|stash| (stash.oid, stash.message))
        .collect()
}

#[test]
fn stash_and_switch_restores_only_its_own_stash() {
    let repo = diverging_branches();
    repo.write("partial.txt", "older\n").unwrap();
    repo.git(&["stash", "push", "-q", "-m", "Older"]).unwrap();
    let older = stash_list(&repo);
    assert_eq!(older.len(), 1);

    // Nothing to stash: the older stash must stay where it is.
    let outcome = run(
        &repo,
        Operation::StashAndSwitch(SwitchTarget::Local("other".into())),
    )
    .unwrap();
    assert_eq!(outcome, OperationOutcome::Done);
    assert_eq!(current_branch(&repo), "other");
    assert_eq!(repo.read("partial.txt").unwrap(), "a\nb\nc\n");
    assert_eq!(stash_list(&repo), older);

    repo.write("partial.txt", "a\nb\nc\nstaged\n").unwrap();
    repo.git(&["add", "partial.txt"]).unwrap();
    repo.write("partial.txt", "a\nb\nc\nstaged\nunstaged\n")
        .unwrap();
    let outcome = run(
        &repo,
        Operation::StashAndSwitch(SwitchTarget::Local("main".into())),
    )
    .unwrap();
    assert_eq!(outcome, OperationOutcome::Done);
    assert_eq!(current_branch(&repo), "main");
    assert_eq!(
        repo.git(&["show", ":partial.txt"]).unwrap(),
        "a\nb\nc\nstaged\n"
    );
    assert_eq!(
        repo.read("partial.txt").unwrap(),
        "a\nb\nc\nstaged\nunstaged\n"
    );
    assert_eq!(stash_list(&repo), older);
}

#[test]
fn confirmed_operations_refuse_a_changed_state() {
    let repo = base_repo();
    let initial = repo.head().unwrap();
    repo.git(&["switch", "-q", "-c", "topic"]).unwrap();
    repo.write("topic.txt", "topic\n").unwrap();
    let shown = repo.commit_all("Topic").unwrap();
    repo.git(&["switch", "-q", "main"]).unwrap();
    repo.git(&["branch", "-f", "topic", &initial.to_string()])
        .unwrap();
    let result = run(
        &repo,
        Operation::DeleteBranch {
            name: "topic".into(),
            force: true,
            expected: Some(shown),
        },
    );
    assert!(matches!(result, Err(GitError::Invalid(_))), "{result:?}");
    assert!(
        load_snapshot(repo.workdir())
            .unwrap()
            .local_branch("topic")
            .is_some()
    );
    run(
        &repo,
        Operation::DeleteBranch {
            name: "topic".into(),
            force: true,
            expected: Some(initial),
        },
    )
    .unwrap();

    repo.write("modified.txt", "two\n").unwrap();
    let second = repo.commit_all("Second").unwrap();
    let result = run(
        &repo,
        Operation::Reset {
            target: initial.to_string(),
            mode: ResetMode::Hard,
            expected: Some(initial),
        },
    );
    assert!(matches!(result, Err(GitError::Invalid(_))), "{result:?}");
    assert_eq!(repo.head().unwrap(), second);

    repo.write("modified.txt", "first stash\n").unwrap();
    repo.git(&["stash", "push", "-q"]).unwrap();
    let shown_stash = stash_list(&repo)[0].0;
    repo.write("modified.txt", "second stash\n").unwrap();
    repo.git(&["stash", "push", "-q"]).unwrap();
    let result = run(
        &repo,
        Operation::StashDrop {
            index: 0,
            expected: Some(shown_stash),
        },
    );
    assert!(matches!(result, Err(GitError::Invalid(_))), "{result:?}");
    assert_eq!(stash_list(&repo).len(), 2);
    run(
        &repo,
        Operation::StashDrop {
            index: 1,
            expected: Some(shown_stash),
        },
    )
    .unwrap();
    assert_eq!(stash_list(&repo).len(), 1);
    assert_ne!(stash_list(&repo)[0].0, shown_stash);
}

fn run(repo: &TestRepo, operation: Operation) -> Result<OperationOutcome, GitError> {
    operation.run(
        &repo.git,
        &repo.location,
        &repo.context(),
        RunOptions::default(),
    )
}

fn run_with_context(
    repo: &TestRepo,
    operation: Operation,
    context: &ExecContext,
) -> Result<OperationOutcome, GitError> {
    operation.run(&repo.git, &repo.location, context, RunOptions::default())
}

fn kinds(entries: &[StatusEntry]) -> Vec<(String, ChangeKind)> {
    entries
        .iter()
        .map(|entry| (entry.path.clone(), entry.kind))
        .collect()
}

fn command_kind(result: Result<OperationOutcome, GitError>) -> CommandErrorKind {
    match result {
        Err(GitError::Command(error)) => error.kind,
        other => panic!("expected a command error, got {other:?}"),
    }
}

fn base_repo() -> TestRepo {
    let repo = TestRepo::new().unwrap();
    repo.write("modified.txt", "one\n").unwrap();
    repo.write("deleted.txt", "gone soon\n").unwrap();
    repo.write(
        "renamed_old.txt",
        &(0..30).map(|ix| format!("line {ix}\n")).collect::<String>(),
    )
    .unwrap();
    repo.write("partial.txt", "a\nb\nc\n").unwrap();
    repo.commit_all("Initial").unwrap();
    repo
}

#[test]
fn status_reports_every_change_kind() {
    let repo = base_repo();
    repo.write("modified.txt", "two\n").unwrap();
    std::fs::remove_file(repo.workdir().join("deleted.txt")).unwrap();
    repo.git(&["mv", "renamed_old.txt", "renamed_new.txt"])
        .unwrap();
    repo.write("added.txt", "new\n").unwrap();
    repo.git(&["add", "added.txt"]).unwrap();
    repo.write("untracked.txt", "untracked\n").unwrap();
    repo.write("partial.txt", "a\nB\nc\n").unwrap();
    repo.git(&["add", "partial.txt"]).unwrap();
    repo.write("partial.txt", "a\nB\nC\n").unwrap();

    let status = load_status(repo.workdir()).unwrap();
    assert_eq!(
        kinds(&status.staged),
        vec![
            ("added.txt".to_string(), ChangeKind::Added),
            ("partial.txt".to_string(), ChangeKind::Modified),
            ("renamed_new.txt".to_string(), ChangeKind::Renamed),
        ]
    );
    let renamed = status
        .staged
        .iter()
        .find(|entry| entry.kind == ChangeKind::Renamed)
        .unwrap();
    assert_eq!(renamed.old_path.as_deref(), Some("renamed_old.txt"));
    assert_eq!(
        kinds(&status.unstaged),
        vec![
            ("deleted.txt".to_string(), ChangeKind::Deleted),
            ("modified.txt".to_string(), ChangeKind::Modified),
            ("partial.txt".to_string(), ChangeKind::Modified),
            ("untracked.txt".to_string(), ChangeKind::Untracked),
        ]
    );
    assert!(status.conflicted.is_empty());
}

#[cfg(unix)]
#[test]
fn status_reports_typechange() {
    let repo = base_repo();
    std::fs::remove_file(repo.workdir().join("modified.txt")).unwrap();
    std::os::unix::fs::symlink("partial.txt", repo.workdir().join("modified.txt")).unwrap();
    let status = load_status(repo.workdir()).unwrap();
    assert_eq!(
        kinds(&status.unstaged),
        vec![("modified.txt".to_string(), ChangeKind::Typechange)]
    );
}

#[test]
fn stage_and_unstage_single_files_and_everything() {
    let repo = base_repo();
    repo.write("modified.txt", "two\n").unwrap();
    repo.write("untracked.txt", "new\n").unwrap();

    run(&repo, Operation::Stage(vec!["untracked.txt".into()])).unwrap();
    let status = load_status(repo.workdir()).unwrap();
    assert_eq!(
        kinds(&status.staged),
        vec![("untracked.txt".to_string(), ChangeKind::Added)]
    );
    assert_eq!(
        kinds(&status.unstaged),
        vec![("modified.txt".to_string(), ChangeKind::Modified)]
    );

    run(&repo, Operation::Unstage(vec!["untracked.txt".into()])).unwrap();
    let status = load_status(repo.workdir()).unwrap();
    assert!(status.staged.is_empty());
    assert_eq!(status.unstaged.len(), 2);

    run(&repo, Operation::StageAll).unwrap();
    let status = load_status(repo.workdir()).unwrap();
    assert_eq!(status.staged.len(), 2);
    assert!(status.unstaged.is_empty());

    run(&repo, Operation::UnstageAll).unwrap();
    let status = load_status(repo.workdir()).unwrap();
    assert!(status.staged.is_empty());
    assert_eq!(status.unstaged.len(), 2);
}

#[test]
fn unstage_on_unborn_head() {
    let repo = TestRepo::new().unwrap();
    repo.write("first.txt", "first\n").unwrap();
    repo.write("second.txt", "second\n").unwrap();
    run(&repo, Operation::StageAll).unwrap();
    run(&repo, Operation::Unstage(vec!["first.txt".into()])).unwrap();
    let status = load_status(repo.workdir()).unwrap();
    assert_eq!(
        kinds(&status.staged),
        vec![("second.txt".to_string(), ChangeKind::Added)]
    );
    assert_eq!(
        kinds(&status.unstaged),
        vec![("first.txt".to_string(), ChangeKind::Untracked)]
    );
    run(&repo, Operation::UnstageAll).unwrap();
    assert!(load_status(repo.workdir()).unwrap().staged.is_empty());
}

#[test]
fn discard_tracked_and_untracked() {
    let repo = base_repo();
    repo.write("modified.txt", "changed\n").unwrap();
    std::fs::remove_file(repo.workdir().join("deleted.txt")).unwrap();
    repo.write("scratch/untracked.txt", "junk\n").unwrap();
    run(
        &repo,
        Operation::Discard {
            tracked: vec!["modified.txt".into(), "deleted.txt".into()],
            untracked: vec!["scratch/untracked.txt".into()],
        },
    )
    .unwrap();
    assert!(load_status(repo.workdir()).unwrap().is_clean());
    assert_eq!(
        std::fs::read_to_string(repo.workdir().join("modified.txt")).unwrap(),
        "one\n"
    );
    assert!(repo.workdir().join("deleted.txt").exists());
}

#[test]
fn commit_uses_the_context_identity() {
    let repo = base_repo();
    repo.write("modified.txt", "two\n").unwrap();
    run(&repo, Operation::StageAll).unwrap();
    let mut context = repo.context();
    context.identity = Some(Identity {
        name: "Work Persona".into(),
        email: "work@example.com".into(),
    });
    run_with_context(
        &repo,
        Operation::Commit {
            message: "Change modified\n\nWith a body".into(),
            amend: false,
        },
        &context,
    )
    .unwrap();
    assert_eq!(
        repo.git(&["log", "-1", "--format=%an <%ae>|%cn <%ce>|%s|%b"])
            .unwrap()
            .trim(),
        "Work Persona <work@example.com>|Work Persona <work@example.com>|Change modified|With a body"
    );
}

#[test]
fn amend_rewrites_the_last_commit() {
    let repo = base_repo();
    let before = repo.head().unwrap();
    repo.write("modified.txt", "two\n").unwrap();
    run(&repo, Operation::StageAll).unwrap();
    run(
        &repo,
        Operation::Commit {
            message: "Initial, amended".into(),
            amend: true,
        },
    )
    .unwrap();
    assert_ne!(repo.head().unwrap(), before);
    assert_eq!(
        repo.git(&["log", "--format=%s"]).unwrap().trim(),
        "Initial, amended"
    );
}

#[cfg(unix)]
#[test]
fn commit_runs_hooks() {
    use std::os::unix::fs::PermissionsExt as _;

    let repo = base_repo();
    let hook = repo.location.git_dir.join("hooks/pre-commit");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::write(
        &hook,
        "#!/bin/sh\necho ran > \"$(git rev-parse --git-dir)/hook-marker\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    repo.write("modified.txt", "two\n").unwrap();
    run(&repo, Operation::StageAll).unwrap();
    run(
        &repo,
        Operation::Commit {
            message: "With hook".into(),
            amend: false,
        },
    )
    .unwrap();
    assert!(repo.location.git_dir.join("hook-marker").exists());
}

#[test]
fn commit_with_nothing_staged_is_classified() {
    let repo = base_repo();
    let result = run(
        &repo,
        Operation::Commit {
            message: "Nothing".into(),
            amend: false,
        },
    );
    assert_eq!(command_kind(result), CommandErrorKind::NothingToCommit);
}

#[test]
fn index_lock_is_classified() {
    let repo = base_repo();
    repo.write("modified.txt", "two\n").unwrap();
    std::fs::write(repo.location.git_dir.join("index.lock"), "").unwrap();
    let result = run(&repo, Operation::Stage(vec!["modified.txt".into()]));
    assert_eq!(command_kind(result), CommandErrorKind::Locked);
}

#[test]
fn paths_are_literal() {
    let repo = base_repo();
    // `*` can't appear in Windows file names; `[1]` is a glob everywhere.
    let mut names = vec!["with space.txt", "-leading-dash.txt", "bracket[1].txt"];
    if cfg!(unix) {
        names.push("star*.txt");
    }
    for name in &names {
        repo.write(name, "content\n").unwrap();
    }
    // A glob would also match these if pathspecs were not literal.
    repo.write("starX.txt", "content\n").unwrap();
    repo.write("bracket1.txt", "content\n").unwrap();
    run(
        &repo,
        Operation::Stage(names.iter().map(|name| name.to_string()).collect()),
    )
    .unwrap();
    let status = load_status(repo.workdir()).unwrap();
    let mut staged: Vec<String> = status
        .staged
        .iter()
        .map(|entry| entry.path.clone())
        .collect();
    staged.sort();
    let mut expected: Vec<String> = names.iter().map(|name| name.to_string()).collect();
    expected.sort();
    assert_eq!(staged, expected);

    run(
        &repo,
        Operation::Unstage(vec!["bracket[1].txt".into(), "-leading-dash.txt".into()]),
    )
    .unwrap();
    let status = load_status(repo.workdir()).unwrap();
    assert_eq!(status.staged.len(), names.len() - 2);

    run(
        &repo,
        Operation::Discard {
            tracked: Vec::new(),
            untracked: vec!["bracket[1].txt".into(), "-leading-dash.txt".into()],
        },
    )
    .unwrap();
    assert!(!repo.workdir().join("bracket[1].txt").exists());
    assert!(repo.workdir().join("bracket1.txt").exists());
    assert!(!repo.workdir().join("-leading-dash.txt").exists());
}

#[cfg(unix)]
#[test]
fn cancel_stops_the_command_and_its_children() {
    use std::{
        os::unix::fs::PermissionsExt as _,
        sync::atomic::Ordering,
        time::{Duration, Instant},
    };

    let repo = base_repo();
    let hook = repo.location.git_dir.join("hooks/pre-commit");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::write(&hook, "#!/bin/sh\nsleep 30\n").unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    repo.write("modified.txt", "two\n").unwrap();
    run(&repo, Operation::StageAll).unwrap();

    let cancel = Arc::new(AtomicBool::new(false));
    let trigger = cancel.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        trigger.store(true, Ordering::Relaxed);
    });
    let start = Instant::now();
    let result = Operation::Commit {
        message: "Slow".into(),
        amend: false,
    }
    .run(
        &repo.git,
        &repo.location,
        &repo.context(),
        RunOptions {
            cancel: Some(cancel),
            ..RunOptions::default()
        },
    );
    assert_eq!(command_kind(result), CommandErrorKind::Cancelled);
    assert!(start.elapsed() < Duration::from_secs(10));
}

/// A repository with a published `main`, plus a second clone of the same
/// remote acting as another developer.
struct Published {
    repo: TestRepo,
    remote: TestRepo,
    other: TestRepo,
}

fn published() -> Published {
    let repo = base_repo();
    let remote = repo.bare_remote().unwrap();
    repo.git(&["push", "-q", "-u", "origin", "main"]).unwrap();
    let other = repo.clone_from(&remote.remote_url()).unwrap();
    Published {
        repo,
        remote,
        other,
    }
}

fn rev(repo: &TestRepo, reference: &str) -> String {
    repo.git(&["rev-parse", reference])
        .unwrap()
        .trim()
        .to_string()
}

#[test]
fn fetch_updates_remote_tracking_refs() {
    let fixture = published();
    fixture.other.write("modified.txt", "from other\n").unwrap();
    fixture.other.commit_all("Other work").unwrap();
    fixture.other.git(&["push", "-q"]).unwrap();
    assert_ne!(
        rev(&fixture.repo, "origin/main"),
        rev(&fixture.other, "HEAD")
    );
    run(&fixture.repo, Operation::Fetch).unwrap();
    assert_eq!(
        rev(&fixture.repo, "origin/main"),
        rev(&fixture.other, "HEAD")
    );
    assert_eq!(
        fixture.remote.location.git_dir,
        fixture.remote.location.workdir
    );
}

#[test]
fn fetch_pull_request_creates_a_local_branch_from_the_pull_ref() {
    let fixture = published();
    fixture
        .other
        .write("contribution.txt", "from a fork\n")
        .unwrap();
    let contribution = fixture.other.commit_all("Contribution").unwrap();
    // GitHub exposes every pull request head as refs/pull/<number>/head.
    fixture
        .other
        .git(&["push", "-q", "origin", "HEAD:refs/pull/7/head"])
        .unwrap();
    run(
        &fixture.repo,
        Operation::FetchPullRequest {
            remote: "origin".into(),
            number: 7,
            branch: "pr/7".into(),
        },
    )
    .unwrap();
    assert_eq!(rev(&fixture.repo, "pr/7"), contribution.to_string());
    assert_eq!(current_branch(&fixture.repo), "main");
}

#[test]
fn pull_fast_forward_only_and_rebase() {
    let fixture = published();
    fixture.other.write("modified.txt", "from other\n").unwrap();
    fixture.other.commit_all("Other work").unwrap();
    fixture.other.git(&["push", "-q"]).unwrap();
    run(
        &fixture.repo,
        Operation::Pull(PullStrategy::FastForwardIfPossible),
    )
    .unwrap();
    assert_eq!(rev(&fixture.repo, "HEAD"), rev(&fixture.other, "HEAD"));

    fixture
        .other
        .write("deleted.txt", "changed by other\n")
        .unwrap();
    fixture.other.commit_all("More other work").unwrap();
    fixture.other.git(&["push", "-q"]).unwrap();
    fixture
        .repo
        .write("partial.txt", "a\nb\nc\nmine\n")
        .unwrap();
    fixture.repo.commit_all("Local work").unwrap();
    let result = run(
        &fixture.repo,
        Operation::Pull(PullStrategy::FastForwardOnly),
    );
    assert_eq!(command_kind(result), CommandErrorKind::Diverged);

    run(&fixture.repo, Operation::Pull(PullStrategy::Rebase)).unwrap();
    assert_eq!(rev(&fixture.repo, "HEAD~1"), rev(&fixture.other, "HEAD"));
    assert_eq!(
        fixture
            .repo
            .git(&["log", "-1", "--format=%s"])
            .unwrap()
            .trim(),
        "Local work"
    );
}

#[test]
fn push_publishes_new_branches_and_reports_rejections() {
    let fixture = published();
    fixture.repo.git(&["switch", "-q", "-c", "topic"]).unwrap();
    fixture.repo.write("topic.txt", "topic\n").unwrap();
    fixture.repo.commit_all("Topic").unwrap();
    run(
        &fixture.repo,
        Operation::Push {
            remote: "origin".into(),
            local_branch: "topic".into(),
            remote_branch: "topic".into(),
            set_upstream: true,
            expected_local: None,
        },
    )
    .unwrap();
    let snapshot = load_snapshot(fixture.repo.workdir()).unwrap();
    let upstream = snapshot.head_upstream().unwrap();
    assert_eq!(
        (upstream.remote.as_str(), upstream.branch.as_str()),
        ("origin", "topic")
    );
    assert!(snapshot.head_is_published);

    // A commit made after the push was approved isn't published with it.
    let approved = ryft_git::parse_oid(&rev(&fixture.repo, "topic")).unwrap();
    fixture.repo.write("topic.txt", "later\n").unwrap();
    fixture.repo.commit_all("Later topic work").unwrap();
    let push_approved = Operation::Push {
        remote: "origin".into(),
        local_branch: "topic".into(),
        remote_branch: "topic".into(),
        set_upstream: false,
        expected_local: Some(approved),
    };
    assert!(run(&fixture.repo, push_approved).is_err());
    assert_eq!(rev(&fixture.remote, "topic"), approved.to_string());
    fixture
        .repo
        .git(&["reset", "-q", "--hard", "HEAD~1"])
        .unwrap();

    fixture.other.write("modified.txt", "from other\n").unwrap();
    fixture.other.commit_all("Other work").unwrap();
    fixture.other.git(&["push", "-q"]).unwrap();
    fixture.repo.git(&["switch", "-q", "main"]).unwrap();
    fixture
        .repo
        .write("partial.txt", "a\nb\nc\nmine\n")
        .unwrap();
    fixture.repo.commit_all("Local work").unwrap();
    let result = run(
        &fixture.repo,
        Operation::Push {
            remote: "origin".into(),
            local_branch: "main".into(),
            remote_branch: "main".into(),
            set_upstream: false,
            expected_local: None,
        },
    );
    assert_eq!(command_kind(result), CommandErrorKind::Rejected);

    // Someone else moved topic since this clone last fetched it.
    let shown = ryft_git::parse_oid(&rev(&fixture.repo, "origin/topic")).unwrap();
    fixture.other.git(&["fetch", "-q"]).unwrap();
    fixture
        .other
        .git(&["switch", "-q", "--track", "origin/topic"])
        .unwrap();
    fixture.other.write("topic.txt", "theirs\n").unwrap();
    fixture.other.commit_all("Their topic work").unwrap();
    fixture.other.git(&["push", "-q"]).unwrap();
    let delete = |expected| Operation::DeleteRemoteBranch {
        remote: "origin".into(),
        branch: "topic".into(),
        expected: Some(expected),
    };
    assert!(run(&fixture.repo, delete(shown)).is_err());
    assert_eq!(
        fixture
            .remote
            .git(&["branch", "--list", "topic"])
            .unwrap()
            .trim(),
        "topic"
    );

    fixture.repo.git(&["fetch", "-q"]).unwrap();
    let fetched = ryft_git::parse_oid(&rev(&fixture.repo, "origin/topic")).unwrap();
    let result = run(&fixture.repo, delete(shown));
    assert!(matches!(result, Err(GitError::Invalid(_))), "{result:?}");
    run(&fixture.repo, delete(fetched)).unwrap();
    assert!(
        fixture
            .remote
            .git(&["branch", "--list", "topic"])
            .unwrap()
            .trim()
            .is_empty()
    );
}

fn remote_with_history(commits: usize) -> TestRepo {
    let repo = TestRepo::new().unwrap();
    ryft_git::test_support::generate_large_history(repo.workdir(), commits).unwrap();
    repo
}

#[test]
fn clone_reports_progress_and_sets_origin() {
    let source = remote_with_history(300);
    let parent = tempfile::tempdir().unwrap();
    let mut phases = Vec::new();
    let mut on_progress = |progress: Progress| phases.push(progress);
    let destination = clone_repository(
        &source.git,
        parent.path(),
        &file_url(source.workdir()),
        "copy",
        &source.context(),
        RunOptions {
            on_progress: Some(&mut on_progress),
            ..RunOptions::default()
        },
    )
    .unwrap();
    assert_eq!(destination, parent.path().join("copy"));
    assert!(phases.iter().any(|progress| progress.percent.is_some()));
    let snapshot = load_snapshot(&destination).unwrap();
    assert_eq!(snapshot.remotes[0].name, "origin");
    assert_eq!(
        rev(&source, "HEAD"),
        snapshot.head_oid().unwrap().to_string()
    );

    let again = clone_repository(
        &source.git,
        parent.path(),
        &file_url(source.workdir()),
        "copy",
        &source.context(),
        RunOptions::default(),
    );
    match again {
        Err(GitError::Invalid(message)) => assert!(message.ends_with("already exists")),
        other => panic!("expected an existing destination error, got {other:?}"),
    }
}

#[test]
fn cancelled_clone_reports_cancelled() {
    let source = remote_with_history(50);
    let parent = tempfile::tempdir().unwrap();
    let result = clone_repository(
        &source.git,
        parent.path(),
        &file_url(source.workdir()),
        "copy",
        &source.context(),
        RunOptions {
            cancel: Some(Arc::new(AtomicBool::new(true))),
            ..RunOptions::default()
        },
    );
    match result {
        Err(GitError::Command(error)) => assert_eq!(error.kind, CommandErrorKind::Cancelled),
        other => panic!("expected cancellation, got {other:?}"),
    }
    assert!(!parent.path().join("copy").exists());
}

#[test]
fn clone_never_removes_a_folder_it_did_not_create() {
    let source = remote_with_history(5);
    let parent = tempfile::tempdir().unwrap();
    let existing = parent.path().join("copy");
    std::fs::create_dir(&existing).unwrap();
    std::fs::write(existing.join("keep.txt"), "mine\n").unwrap();
    let clone = |name: &str, url: &str| {
        clone_repository(
            &source.git,
            parent.path(),
            url,
            name,
            &source.context(),
            RunOptions::default(),
        )
    };
    let url = file_url(source.workdir());
    match clone("copy", &url) {
        Err(GitError::Invalid(message)) => assert!(message.ends_with("already exists")),
        other => panic!("expected an existing destination error, got {other:?}"),
    }
    assert_eq!(
        std::fs::read_to_string(existing.join("keep.txt")).unwrap(),
        "mine\n"
    );

    for name in ["", ".", "..", "a/b", "a\\b", "../copy", "/tmp"] {
        match clone(name, &url) {
            Err(GitError::Invalid(message)) => {
                assert!(message.contains("isn't a valid folder name"), "{message}")
            }
            other => panic!("expected {name:?} to be refused, got {other:?}"),
        }
    }
    assert!(existing.join("keep.txt").exists());

    let missing = parent.path().join("no-such-repository");
    assert!(clone("failed", &file_url(&missing)).is_err());
    assert!(!parent.path().join("failed").exists());
}

#[test]
fn init_creates_a_repository_on_the_requested_branch() {
    let repo = TestRepo::new().unwrap();
    let parent = tempfile::tempdir().unwrap();
    let path = parent.path().join("fresh");
    init_repository(&repo.git, &path, "trunk", ryft_git::ObjectFormat::Sha1).unwrap();
    let snapshot = load_snapshot(&path).unwrap();
    assert_eq!(
        snapshot.head,
        HeadState::Unborn {
            name: "trunk".into()
        }
    );
    // The setting wins over Git's own default, whichever that is.
    assert_eq!(snapshot.object_format, ryft_git::ObjectFormat::Sha1);
    let sha256 = parent.path().join("sha256");
    init_repository(&repo.git, &sha256, "main", ryft_git::ObjectFormat::Sha256).unwrap();
    assert_eq!(
        load_snapshot(&sha256).unwrap().object_format,
        ryft_git::ObjectFormat::Sha256
    );
}

fn subjects(repo: &TestRepo, range: &str) -> Vec<String> {
    repo.git(&["log", "--format=%s", range])
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect()
}

#[test]
fn stash_push_apply_pop_and_drop() {
    let repo = base_repo();
    repo.write("modified.txt", "first stash\n").unwrap();
    run(
        &repo,
        Operation::StashPush {
            message: Some("First".into()),
            include_untracked: false,
        },
    )
    .unwrap();
    repo.write("modified.txt", "second stash\n").unwrap();
    repo.write("untracked.txt", "new\n").unwrap();
    run(
        &repo,
        Operation::StashPush {
            message: Some("Second".into()),
            include_untracked: true,
        },
    )
    .unwrap();
    assert!(load_status(repo.workdir()).unwrap().is_clean());
    let stashes = load_snapshot(repo.workdir()).unwrap().stashes;
    let messages: Vec<_> = stashes
        .iter()
        .map(|stash| {
            (
                stash.index,
                stash.message.ends_with("Second") || stash.message.ends_with("First"),
            )
        })
        .collect();
    assert_eq!(messages, vec![(0, true), (1, true)]);
    assert!(stashes[0].message.ends_with("Second"));
    assert!(stashes[1].message.ends_with("First"));

    run(&repo, Operation::StashApply(1)).unwrap();
    assert_eq!(repo.read("modified.txt").unwrap(), "first stash\n");
    assert_eq!(load_snapshot(repo.workdir()).unwrap().stashes.len(), 2);
    repo.git(&["checkout", "--", "modified.txt"]).unwrap();

    run(&repo, Operation::StashPop(0)).unwrap();
    assert_eq!(repo.read("modified.txt").unwrap(), "second stash\n");
    assert_eq!(repo.read("untracked.txt").unwrap(), "new\n");
    let remaining = load_snapshot(repo.workdir()).unwrap().stashes;
    assert_eq!(remaining.len(), 1);
    assert!(remaining[0].message.ends_with("First"));

    run(
        &repo,
        Operation::StashDrop {
            index: 0,
            expected: None,
        },
    )
    .unwrap();
    assert!(load_snapshot(repo.workdir()).unwrap().stashes.is_empty());
}

/// `main` and `other` both change `f.txt` after a shared base.
fn conflicting_branches() -> TestRepo {
    let repo = TestRepo::new().unwrap();
    repo.write("f.txt", "base\n").unwrap();
    repo.commit_all("Base").unwrap();
    repo.git(&["switch", "-q", "-c", "other"]).unwrap();
    repo.write("f.txt", "theirs\n").unwrap();
    repo.commit_all("Theirs").unwrap();
    repo.git(&["switch", "-q", "main"]).unwrap();
    repo.write("f.txt", "ours\n").unwrap();
    repo.commit_all("Ours").unwrap();
    repo
}

#[test]
fn clean_merge_creates_a_merge_commit() {
    let repo = base_repo();
    repo.git(&["switch", "-q", "-c", "topic"]).unwrap();
    repo.write("topic.txt", "topic\n").unwrap();
    repo.commit_all("Topic").unwrap();
    repo.git(&["switch", "-q", "main"]).unwrap();
    repo.write("main.txt", "main\n").unwrap();
    repo.commit_all("Main").unwrap();
    run(
        &repo,
        repo.merge_operation("topic", MergeMode::Default).unwrap(),
    )
    .unwrap();
    assert_eq!(rev(&repo, "HEAD^2"), rev(&repo, "topic"));
    assert_eq!(
        load_snapshot(repo.workdir()).unwrap().state,
        SequenceState::Clean
    );
}

#[test]
fn merge_conflicts_can_be_aborted_or_resolved_and_continued() {
    let repo = conflicting_branches();
    let ours = rev(&repo, "HEAD");
    let merge = repo.merge_operation("other", MergeMode::Default).unwrap();
    assert_eq!(
        command_kind(run(&repo, merge.clone())),
        CommandErrorKind::Conflict
    );
    let snapshot = load_snapshot(repo.workdir()).unwrap();
    assert_eq!(snapshot.state, SequenceState::Merge);
    let status = load_status(repo.workdir()).unwrap();
    assert_eq!(
        status
            .conflicted
            .iter()
            .map(|entry| entry.path.as_str())
            .collect::<Vec<_>>(),
        vec!["f.txt"]
    );

    run(&repo, Operation::Abort(SequenceKind::Merge)).unwrap();
    assert_eq!(
        load_snapshot(repo.workdir()).unwrap().state,
        SequenceState::Clean
    );
    assert_eq!(rev(&repo, "HEAD"), ours);
    assert_eq!(repo.read("f.txt").unwrap(), "ours\n");

    assert_eq!(command_kind(run(&repo, merge)), CommandErrorKind::Conflict);
    repo.write("f.txt", "ours and theirs\n").unwrap();
    run(&repo, Operation::MarkResolved(vec!["f.txt".into()])).unwrap();
    assert!(load_status(repo.workdir()).unwrap().conflicted.is_empty());
    run(&repo, Operation::Continue(SequenceKind::Merge, None)).unwrap();
    assert_eq!(
        load_snapshot(repo.workdir()).unwrap().state,
        SequenceState::Clean
    );
    assert_eq!(rev(&repo, "HEAD^1"), ours);
    assert_eq!(rev(&repo, "HEAD^2"), rev(&repo, "other"));
    assert_eq!(repo.read("f.txt").unwrap(), "ours and theirs\n");
    assert_eq!(
        repo.git(&["log", "-1", "--format=%B"]).unwrap().trim(),
        "Merge branch 'other'"
    );
}

#[test]
fn take_side_resolves_with_one_version() {
    let repo = conflicting_branches();
    let merge = repo.merge_operation("other", MergeMode::Default).unwrap();
    assert_eq!(command_kind(run(&repo, merge)), CommandErrorKind::Conflict);
    run(
        &repo,
        Operation::TakeSide {
            path: "f.txt".into(),
            side: ConflictSide::Theirs,
        },
    )
    .unwrap();
    assert_eq!(repo.read("f.txt").unwrap(), "theirs\n");
    assert!(load_status(repo.workdir()).unwrap().conflicted.is_empty());
}

#[test]
fn cherry_pick_and_revert_including_merge_commits() {
    let repo = base_repo();
    repo.git(&["switch", "-q", "-c", "topic"]).unwrap();
    repo.write("topic.txt", "topic\n").unwrap();
    let topic = repo.commit_all("Topic").unwrap();
    repo.git(&["switch", "-q", "main"]).unwrap();
    run(
        &repo,
        Operation::CherryPick {
            oids: vec![topic],
            mainline: false,
        },
    )
    .unwrap();
    assert_eq!(subjects(&repo, "-1"), vec!["Topic"]);
    assert_eq!(repo.read("topic.txt").unwrap(), "topic\n");

    repo.git(&["switch", "-q", "topic"]).unwrap();
    repo.write("second.txt", "second\n").unwrap();
    let second = repo.commit_all("Second").unwrap();
    repo.write("third.txt", "third\n").unwrap();
    let third = repo.commit_all("Third").unwrap();
    repo.git(&["switch", "-q", "main"]).unwrap();
    run(
        &repo,
        Operation::CherryPick {
            oids: vec![second, third],
            mainline: false,
        },
    )
    .unwrap();
    assert_eq!(subjects(&repo, "-3"), vec!["Third", "Second", "Topic"]);
    repo.git(&["reset", "-q", "--hard", "HEAD~2"]).unwrap();
    assert_eq!(
        ryft_git::commits_in_head(repo.workdir(), &[topic, second, third]).unwrap(),
        Vec::<ryft_git::Oid>::new()
    );

    // A commit that is already applied stops the sequence as empty; Skip
    // moves on to the next one.
    repo.git(&["cherry-pick", &second.to_string()]).unwrap();
    assert_eq!(
        ryft_git::commits_in_head(repo.workdir(), &[topic, second, third]).unwrap(),
        Vec::<ryft_git::Oid>::new(),
        "a cherry-picked copy is a different commit"
    );
    let copied = repo.head().unwrap();
    assert_eq!(
        ryft_git::commits_in_head(repo.workdir(), &[copied, third]).unwrap(),
        vec![copied]
    );
    assert!(
        run(
            &repo,
            Operation::CherryPick {
                oids: vec![second, third],
                mainline: false,
            },
        )
        .is_err()
    );
    assert_eq!(
        load_snapshot(repo.workdir()).unwrap().state,
        SequenceState::CherryPick
    );
    run(&repo, Operation::Skip(SequenceKind::CherryPick)).unwrap();
    assert_eq!(
        load_snapshot(repo.workdir()).unwrap().state,
        SequenceState::Clean
    );
    assert_eq!(subjects(&repo, "-3"), vec!["Third", "Second", "Topic"]);
    repo.git(&["reset", "-q", "--hard", "HEAD~2"]).unwrap();

    let picked = repo.head().unwrap();
    run(
        &repo,
        Operation::Revert {
            oid: picked,
            mainline: false,
        },
    )
    .unwrap();
    assert!(subjects(&repo, "-1")[0].starts_with("Revert \"Topic\""));
    assert!(repo.read("topic.txt").is_err());

    repo.git(&["switch", "-q", "-c", "feature"]).unwrap();
    repo.write("feature.txt", "feature\n").unwrap();
    repo.commit_all("Feature").unwrap();
    repo.git(&["switch", "-q", "main"]).unwrap();
    repo.git(&["merge", "-q", "--no-ff", "feature", "-m", "Merge feature"])
        .unwrap();
    let merge = repo.head().unwrap();
    run(
        &repo,
        Operation::Revert {
            oid: merge,
            mainline: true,
        },
    )
    .unwrap();
    assert!(repo.read("feature.txt").is_err());
    repo.git(&["switch", "-q", "-c", "elsewhere", "HEAD~2"])
        .unwrap();
    run(
        &repo,
        Operation::CherryPick {
            oids: vec![merge],
            mainline: true,
        },
    )
    .unwrap();
    assert_eq!(repo.read("feature.txt").unwrap(), "feature\n");
}

#[test]
fn rebase_with_a_conflict_continues_after_resolution() {
    let repo = conflicting_branches();
    repo.git(&["switch", "-q", "other"]).unwrap();
    let result = run(
        &repo,
        Operation::Rebase {
            onto: "main".into(),
        },
    );
    assert_eq!(command_kind(result), CommandErrorKind::Conflict);
    assert_eq!(
        load_snapshot(repo.workdir()).unwrap().state,
        SequenceState::Rebase
    );
    repo.write("f.txt", "ours then theirs\n").unwrap();
    run(&repo, Operation::MarkResolved(vec!["f.txt".into()])).unwrap();
    run(&repo, Operation::Continue(SequenceKind::Rebase, None)).unwrap();
    assert_eq!(
        load_snapshot(repo.workdir()).unwrap().state,
        SequenceState::Clean
    );
    assert_eq!(subjects(&repo, "HEAD"), vec!["Theirs", "Ours", "Base"]);
    assert_eq!(current_branch(&repo), "other");
}

#[test]
fn tags_are_created_pushed_and_deleted() {
    let fixture = published();
    let head = rev(&fixture.repo, "HEAD");
    run(
        &fixture.repo,
        Operation::CreateTag {
            name: "v1.0".into(),
            target: head.clone(),
            message: Some("First release\n\nWith notes".into()),
            sign: false,
        },
    )
    .unwrap();
    run(
        &fixture.repo,
        Operation::CreateTag {
            name: "light".into(),
            target: "HEAD".into(),
            message: None,
            sign: false,
        },
    )
    .unwrap();
    assert_eq!(
        fixture
            .repo
            .git(&["cat-file", "-t", "v1.0"])
            .unwrap()
            .trim(),
        "tag"
    );
    assert_eq!(rev(&fixture.repo, "v1.0^{commit}"), head);
    assert_eq!(
        fixture
            .repo
            .git(&["tag", "-l", "--format=%(contents)", "v1.0"])
            .unwrap()
            .trim(),
        "First release\n\nWith notes"
    );
    assert_eq!(
        fixture
            .repo
            .git(&["cat-file", "-t", "light"])
            .unwrap()
            .trim(),
        "commit"
    );

    let push = Operation::PushTag {
        remote: "origin".into(),
        name: "v1.0".into(),
    };
    assert!(push.is_network());
    run(&fixture.repo, push).unwrap();
    assert_eq!(rev(&fixture.remote, "v1.0^{commit}"), head);
    run(
        &fixture.repo,
        Operation::DeleteRemoteTag {
            remote: "origin".into(),
            name: "v1.0".into(),
        },
    )
    .unwrap();
    assert!(
        fixture
            .remote
            .git(&["tag", "-l"])
            .unwrap()
            .trim()
            .is_empty()
    );
    run(
        &fixture.repo,
        Operation::DeleteTag {
            name: "light".into(),
        },
    )
    .unwrap();
    assert_eq!(fixture.repo.git(&["tag", "-l"]).unwrap().trim(), "v1.0");
}

#[test]
fn reset_modes_move_the_branch() {
    let repo = base_repo();
    let first = repo.head().unwrap();
    repo.write("modified.txt", "two\n").unwrap();
    repo.commit_all("Second").unwrap();
    repo.write("modified.txt", "three\n").unwrap();
    repo.commit_all("Third").unwrap();

    run(
        &repo,
        Operation::Reset {
            target: "HEAD~1".into(),
            mode: ResetMode::Soft,
            expected: None,
        },
    )
    .unwrap();
    assert_eq!(subjects(&repo, "HEAD"), vec!["Second", "Initial"]);
    let status = load_status(repo.workdir()).unwrap();
    assert_eq!(
        kinds(&status.staged),
        vec![("modified.txt".to_string(), ChangeKind::Modified)]
    );

    run(
        &repo,
        Operation::Reset {
            target: "HEAD".into(),
            mode: ResetMode::Mixed,
            expected: None,
        },
    )
    .unwrap();
    let status = load_status(repo.workdir()).unwrap();
    assert!(status.staged.is_empty());
    assert_eq!(status.unstaged.len(), 1);

    run(
        &repo,
        Operation::Reset {
            target: first.to_string(),
            mode: ResetMode::Hard,
            expected: Some(repo.head().unwrap()),
        },
    )
    .unwrap();
    assert_eq!(subjects(&repo, "HEAD"), vec!["Initial"]);
    assert!(load_status(repo.workdir()).unwrap().unstaged.is_empty());
    assert_eq!(
        std::fs::read_to_string(repo.workdir().join("modified.txt")).unwrap(),
        "one\n"
    );
}

fn file_patch(text: &FilePatch) -> ParsedPatch {
    match text {
        FilePatch::Text(text) => parse_patch(text),
        FilePatch::TooLarge { .. } => panic!("patch too large"),
        FilePatch::Image { .. } => panic!("unexpected image patch"),
    }
}

#[test]
fn hunks_and_lines_are_staged_unstaged_and_discarded() {
    let repo = TestRepo::new().unwrap();
    let original: String = (1..=20).map(|ix| format!("line {ix}\n")).collect();
    repo.write("f.txt", &original).unwrap();
    repo.commit_all("Twenty lines").unwrap();
    let edited = original
        .replace("line 2\n", "line two\n")
        .replace("line 18\n", "line 18\nline 18.5\nline 18.75\n");
    repo.write("f.txt", &edited).unwrap();

    let unstaged = file_patch(
        &unstaged_file_patch(
            repo.workdir(),
            "f.txt",
            &PatchScope::File,
            PatchOptions::default(),
        )
        .unwrap(),
    );
    assert_eq!(unstaged.hunks.len(), 2);
    // Stage only the first hunk.
    let first_hunk = partial_patch(&unstaged, false, |hunk, _| hunk == 0).unwrap();
    run(
        &repo,
        Operation::ApplyPatch {
            patch: first_hunk,
            kind: PatchKind::Stage,
            path: "f.txt".into(),
        },
    )
    .unwrap();
    let cached = repo.git(&["diff", "--cached", "-U0"]).unwrap();
    assert!(cached.contains("+line two"));
    assert!(!cached.contains("18.5"));

    // Stage one of the two added lines of the second hunk.
    let unstaged = file_patch(
        &unstaged_file_patch(
            repo.workdir(),
            "f.txt",
            &PatchScope::File,
            PatchOptions::default(),
        )
        .unwrap(),
    );
    let one_line = partial_patch(&unstaged, false, |_, line| line.new_line == Some(19)).unwrap();
    run(
        &repo,
        Operation::ApplyPatch {
            patch: one_line,
            kind: PatchKind::Stage,
            path: "f.txt".into(),
        },
    )
    .unwrap();
    let index = repo.git(&["show", ":f.txt"]).unwrap();
    assert!(index.contains("line 18\nline 18.5\nline 19\n"));
    assert!(!index.contains("18.75"));

    // Unstage the first hunk again.
    let staged = file_patch(
        &staged_file_patch(
            repo.workdir(),
            "f.txt",
            &PatchScope::File,
            PatchOptions::default(),
        )
        .unwrap(),
    );
    let unstage = partial_patch(&staged, true, |hunk, _| hunk == 0).unwrap();
    run(
        &repo,
        Operation::ApplyPatch {
            patch: unstage,
            kind: PatchKind::Unstage,
            path: "f.txt".into(),
        },
    )
    .unwrap();
    let index = repo.git(&["show", ":f.txt"]).unwrap();
    assert!(index.contains("line 2\n"));
    assert!(index.contains("line 18.5"));

    // Discard the line that only exists in the working tree.
    let unstaged = file_patch(
        &unstaged_file_patch(
            repo.workdir(),
            "f.txt",
            &PatchScope::File,
            PatchOptions::default(),
        )
        .unwrap(),
    );
    let discard = partial_patch(&unstaged, true, |_, line| {
        line.origin == '+' && line.new_line == Some(20)
    })
    .unwrap();
    run(
        &repo,
        Operation::ApplyPatch {
            patch: discard,
            kind: PatchKind::Discard,
            path: "f.txt".into(),
        },
    )
    .unwrap();
    let worktree = std::fs::read_to_string(repo.workdir().join("f.txt")).unwrap();
    assert!(!worktree.contains("18.75"));
    assert!(worktree.contains("line two"));
    assert!(worktree.contains("line 18.5"));
}

fn repo_with_submodule() -> (TestRepo, TestRepo) {
    let library = TestRepo::new().unwrap();
    library.write("lib.txt", "library\n").unwrap();
    library.commit_all("Library").unwrap();
    let repo = TestRepo::new().unwrap();
    repo.write("app.txt", "app\n").unwrap();
    repo.commit_all("App").unwrap();
    repo.add_submodule(&library, "sub").unwrap();
    (repo, library)
}

#[test]
fn clone_checks_out_submodules() {
    let (repo, _library) = repo_with_submodule();
    let parent = tempfile::tempdir().unwrap();
    let destination = clone_repository(
        &repo.git,
        parent.path(),
        &file_url(repo.workdir()),
        "copy",
        &repo.submodule_context(),
        RunOptions::default(),
    )
    .unwrap();
    assert_eq!(
        std::fs::read_to_string(destination.join("sub/lib.txt")).unwrap(),
        "library\n"
    );
}

#[test]
fn submodule_update_initializes_a_plain_clone() {
    let (repo, _library) = repo_with_submodule();
    let clone = repo.clone_from(&file_url(repo.workdir())).unwrap();
    let snapshot = load_snapshot(clone.workdir()).unwrap();
    assert_eq!(snapshot.submodules[0].state, SubmoduleState::Uninitialized);

    run_with_context(
        &clone,
        Operation::SubmoduleUpdate { paths: vec![] },
        &clone.submodule_context(),
    )
    .unwrap();
    let snapshot = load_snapshot(clone.workdir()).unwrap();
    assert_eq!(snapshot.submodules[0].state, SubmoduleState::UpToDate);
    assert_eq!(clone.read("sub/lib.txt").unwrap(), "library\n");
}

#[test]
fn worktrees_are_added_listed_and_removed() {
    let repo = base_repo();
    let parent = tempfile::tempdir().unwrap();
    let path = parent.path().join("wt");
    run(
        &repo,
        Operation::AddWorktree {
            path: path.clone(),
            branch: "feature".into(),
            create_branch: true,
        },
    )
    .unwrap();

    let worktrees = load_snapshot(repo.workdir()).unwrap().worktrees;
    assert_eq!(worktrees.len(), 2);
    assert!(worktrees[0].is_main && worktrees[0].is_current);
    assert_eq!(worktrees[0].branch.as_deref(), Some("main"));
    assert_eq!(worktrees[1].branch.as_deref(), Some("feature"));
    assert_eq!(worktrees[1].head, Some(repo.head().unwrap()));
    assert!(!worktrees[1].is_main && !worktrees[1].is_current && !worktrees[1].prunable);

    let location = discover_repository(&path).unwrap();
    let worktrees = load_snapshot(&location.workdir).unwrap().worktrees;
    assert_eq!(worktrees.len(), 2);
    assert!(!worktrees[0].is_current);
    assert!(worktrees[1].is_current);
    let common_dir = ryft_git::common_dir(&location.workdir).unwrap();
    assert_eq!(
        std::fs::canonicalize(common_dir).unwrap(),
        std::fs::canonicalize(&repo.location.git_dir).unwrap()
    );

    std::fs::write(path.join("untracked.txt"), "new\n").unwrap();
    let result = run(
        &repo,
        Operation::RemoveWorktree {
            path: path.clone(),
            force: false,
        },
    );
    match result {
        Err(GitError::Command(error)) => assert!(error.stderr.contains("--force")),
        other => panic!("expected a refusal without --force, got {other:?}"),
    }
    run(
        &repo,
        Operation::RemoveWorktree {
            path: path.clone(),
            force: true,
        },
    )
    .unwrap();
    assert!(!path.exists());
    assert!(load_snapshot(repo.workdir()).unwrap().worktrees.is_empty());
}

#[test]
fn ignore_path_appends_each_pattern_once() {
    let repo = TestRepo::new().unwrap();
    repo.write(".gitignore", "target").unwrap();
    let ignore = |pattern: &str| {
        run(
            &repo,
            Operation::IgnorePath {
                pattern: pattern.into(),
            },
        )
        .unwrap()
    };
    ignore("*.log");
    ignore("*.log");
    assert_eq!(repo.read(".gitignore").unwrap(), "target\n*.log\n");
    repo.write("debug.log", "noise\n").unwrap();
    let status = load_status(repo.workdir()).unwrap();
    assert!(
        !status
            .unstaged
            .iter()
            .any(|entry| entry.path == "debug.log")
    );
}

/// The exact bytes `path` has in the index.
fn index_bytes(repo: &TestRepo, path: &str) -> Vec<u8> {
    let repository = git2::Repository::open(repo.workdir()).unwrap();
    let entry = repository
        .index()
        .unwrap()
        .get_path(std::path::Path::new(path), 0)
        .unwrap();
    repository.find_blob(entry.id).unwrap().content().to_vec()
}

#[test]
fn partial_staging_keeps_crlf_line_endings() {
    let repo = TestRepo::new().unwrap();
    repo.git(&["config", "core.autocrlf", "false"]).unwrap();
    repo.write(
        "f.txt",
        "one\r\ntwo\r\nthree\r\nfour\r\nfive\r\nsix\r\nseven\r\neight\r\n",
    )
    .unwrap();
    repo.commit_all("CRLF").unwrap();
    repo.write(
        "f.txt",
        "one\r\nTWO\r\nthree\r\nfour\r\nfive\r\nsix\r\nseven\r\nEIGHT\r\n",
    )
    .unwrap();

    let unstaged = file_patch(
        &unstaged_file_patch(
            repo.workdir(),
            "f.txt",
            &PatchScope::File,
            PatchOptions::default(),
        )
        .unwrap(),
    );
    let second_line = partial_patch(&unstaged, false, |_, line| {
        line.old_line == Some(2) || line.new_line == Some(2)
    })
    .unwrap();
    run(
        &repo,
        Operation::ApplyPatch {
            patch: second_line,
            kind: PatchKind::Stage,
            path: "f.txt".into(),
        },
    )
    .unwrap();
    assert_eq!(
        index_bytes(&repo, "f.txt"),
        b"one\r\nTWO\r\nthree\r\nfour\r\nfive\r\nsix\r\nseven\r\neight\r\n"
    );
}

#[test]
fn partial_staging_and_discarding_keep_non_utf8_bytes() {
    let repo = TestRepo::new().unwrap();
    let path = repo.workdir().join("latin1.txt");
    std::fs::write(&path, b"caf\xe9\nmiddle\nr\xe9sum\xe9").unwrap();
    repo.commit_all("Latin-1").unwrap();
    std::fs::write(&path, b"CAF\xc9\nmiddle\nR\xc9SUM\xc9").unwrap();

    // Stage the first line only; the last line has no newline at the end.
    let unstaged = file_patch(
        &unstaged_file_patch(
            repo.workdir(),
            "latin1.txt",
            &PatchScope::File,
            PatchOptions::default(),
        )
        .unwrap(),
    );
    let first_line = partial_patch(&unstaged, false, |_, line| {
        line.old_line == Some(1) || line.new_line == Some(1)
    })
    .unwrap();
    run(
        &repo,
        Operation::ApplyPatch {
            patch: first_line,
            kind: PatchKind::Stage,
            path: "latin1.txt".into(),
        },
    )
    .unwrap();
    assert_eq!(
        index_bytes(&repo, "latin1.txt"),
        b"CAF\xc9\nmiddle\nr\xe9sum\xe9"
    );

    // Discard the remaining working tree change to the last line.
    let unstaged = file_patch(
        &unstaged_file_patch(
            repo.workdir(),
            "latin1.txt",
            &PatchScope::File,
            PatchOptions::default(),
        )
        .unwrap(),
    );
    let last_line = partial_patch(&unstaged, true, |_, _| true).unwrap();
    run(
        &repo,
        Operation::ApplyPatch {
            patch: last_line,
            kind: PatchKind::Discard,
            path: "latin1.txt".into(),
        },
    )
    .unwrap();
    assert_eq!(
        std::fs::read(&path).unwrap(),
        b"CAF\xc9\nmiddle\nr\xe9sum\xe9"
    );
}

/// `fixture.repo` has `topic` published as `origin/review/topic`, then
/// amended locally, so only a force push can publish it.
fn rewritten_topic(fixture: &Published) -> (ryft_git::Oid, ryft_git::Oid) {
    let repo = &fixture.repo;
    repo.git(&["switch", "-q", "-c", "topic"]).unwrap();
    repo.write("topic.txt", "first draft\n").unwrap();
    let published = repo.commit_all("Topic draft").unwrap();
    repo.git(&["push", "-q", "-u", "origin", "topic:review/topic"])
        .unwrap();
    repo.write("topic.txt", "rewritten\n").unwrap();
    repo.git(&["add", "-A"]).unwrap();
    repo.git(&["commit", "-q", "--amend", "-m", "Topic rewritten"])
        .unwrap();
    (repo.head().unwrap(), published)
}

fn lease_push(local: ryft_git::Oid, remote: ryft_git::Oid) -> Operation {
    Operation::PushWithLease {
        remote: "origin".into(),
        local_branch: "topic".into(),
        remote_branch: "review/topic".into(),
        expected_local: local,
        expected_remote: remote,
    }
}

#[test]
fn git_workflow_force_push_with_lease_moves_only_the_confirmed_branch() {
    let fixture = published();
    let main_before = rev(&fixture.remote, "main");
    let (local, published) = rewritten_topic(&fixture);
    let normal = run(
        &fixture.repo,
        Operation::Push {
            remote: "origin".into(),
            local_branch: "topic".into(),
            remote_branch: "review/topic".into(),
            set_upstream: false,
            expected_local: None,
        },
    );
    assert_eq!(command_kind(normal), CommandErrorKind::Rejected);
    // A tag that push.followTags would otherwise send along.
    fixture
        .repo
        .git(&["tag", "-a", "-m", "Release", "v1"])
        .unwrap();
    fixture
        .repo
        .git(&["config", "push.followTags", "true"])
        .unwrap();

    let replaced = ryft_git::force_push_preview(fixture.repo.workdir(), local, published).unwrap();
    assert_eq!(
        replaced.iter().map(|commit| commit.oid).collect::<Vec<_>>(),
        vec![published]
    );
    run(&fixture.repo, lease_push(local, published)).unwrap();
    assert_eq!(rev(&fixture.remote, "review/topic"), local.to_string());
    assert_eq!(rev(&fixture.remote, "main"), main_before);
    assert!(
        fixture
            .remote
            .git(&["tag", "--list"])
            .unwrap()
            .trim()
            .is_empty()
    );
    assert!(
        fixture
            .remote
            .git(&["branch", "--list", "topic"])
            .unwrap()
            .trim()
            .is_empty()
    );
}

#[test]
fn git_workflow_force_push_refuses_a_remote_branch_that_moved_after_the_preview() {
    let fixture = published();
    let (local, published) = rewritten_topic(&fixture);
    let operation = lease_push(local, published);
    fixture.other.git(&["fetch", "-q"]).unwrap();
    fixture
        .other
        .git(&["switch", "-q", "-c", "theirs", "origin/review/topic"])
        .unwrap();
    fixture.other.write("theirs.txt", "theirs\n").unwrap();
    let theirs = fixture.other.commit_all("Their review fix").unwrap();
    fixture
        .other
        .git(&["push", "-q", "origin", "theirs:review/topic"])
        .unwrap();

    // Without a fetch, the remote refuses the lease.
    let result = run(&fixture.repo, operation.clone());
    match &result {
        Err(GitError::Command(error)) => {
            assert_eq!(error.kind, CommandErrorKind::Rejected);
            assert!(error.stderr.contains("stale info"), "{}", error.stderr);
        }
        other => panic!("expected a rejected push, got {other:?}"),
    }
    assert_eq!(rev(&fixture.remote, "review/topic"), theirs.to_string());

    // A background fetch moves the tracking branch; the confirmed push
    // still doesn't run.
    fixture.repo.git(&["fetch", "-q"]).unwrap();
    let result = run(&fixture.repo, operation);
    assert!(matches!(result, Err(GitError::Invalid(_))), "{result:?}");
    assert_eq!(rev(&fixture.remote, "review/topic"), theirs.to_string());
}

#[test]
fn git_workflow_force_push_refuses_a_local_branch_that_moved_after_the_preview() {
    let fixture = published();
    let (local, published) = rewritten_topic(&fixture);
    fixture.repo.write("later.txt", "later\n").unwrap();
    fixture.repo.commit_all("Later work").unwrap();
    let result = run(&fixture.repo, lease_push(local, published));
    assert!(matches!(result, Err(GitError::Invalid(_))), "{result:?}");
    assert_eq!(rev(&fixture.remote, "review/topic"), published.to_string());

    fixture
        .repo
        .git(&["reset", "-q", "--hard", &local.to_string()])
        .unwrap();
    fixture
        .repo
        .git(&["config", "remote.origin.mirror", "true"])
        .unwrap();
    let result = run(&fixture.repo, lease_push(local, published));
    assert!(matches!(result, Err(GitError::Invalid(_))), "{result:?}");
    assert_eq!(rev(&fixture.remote, "review/topic"), published.to_string());
}

#[test]
fn git_workflow_reflog_recovers_an_abandoned_commit_into_a_new_branch() {
    let repo = base_repo();
    let main = repo.head().unwrap();
    repo.git(&["switch", "-q", "--detach"]).unwrap();
    repo.write("abandoned.txt", "lost work\n").unwrap();
    let abandoned = repo.commit_all("Abandoned").unwrap();
    repo.git(&["switch", "-q", "main"]).unwrap();
    repo.write("modified.txt", "uncommitted\n").unwrap();
    repo.git(&["add", "modified.txt"]).unwrap();
    repo.write("partial.txt", "not staged\n").unwrap();
    let status_before = repo.git(&["status", "--porcelain=v2"]).unwrap();

    let entry = ryft_git::head_reflog(repo.workdir())
        .unwrap()
        .into_iter()
        .find(|entry| entry.oid == abandoned)
        .unwrap();
    // HEAD moves between picking the entry and creating the branch, so
    // `HEAD@{n}` now names another commit; the full id still names it.
    repo.git(&["switch", "-q", "-c", "elsewhere"]).unwrap();
    let selector = format!("HEAD@{{{}}}", entry.index);
    assert_ne!(rev(&repo, &selector), abandoned.to_string());
    run(
        &repo,
        Operation::CreateBranch {
            name: "rescued".into(),
            start: entry.oid.to_string(),
            checkout: false,
        },
    )
    .unwrap();
    assert_eq!(rev(&repo, "refs/heads/rescued"), abandoned.to_string());
    assert_eq!(repo.head().unwrap(), main);
    assert_eq!(current_branch(&repo), "elsewhere");
    assert_eq!(
        repo.git(&["status", "--porcelain=v2"]).unwrap(),
        status_before
    );
    assert_eq!(repo.read("partial.txt").unwrap(), "not staged\n");

    let duplicate = run(
        &repo,
        Operation::CreateBranch {
            name: "main".into(),
            start: entry.oid.to_string(),
            checkout: false,
        },
    );
    assert!(duplicate.is_err());
    assert_eq!(rev(&repo, "refs/heads/main"), main.to_string());
}

fn parents(repo: &TestRepo, revision: &str) -> usize {
    repo.git(&["rev-list", "--parents", "-n", "1", revision])
        .unwrap()
        .split_whitespace()
        .count()
        - 1
}

fn assert_refused(result: Result<OperationOutcome, GitError>, message: &str) {
    match result {
        Err(GitError::Invalid(refusal)) => assert_eq!(refusal, message),
        other => panic!("expected “{message}”, got {other:?}"),
    }
}

#[test]
fn git_workflow_merge_modes_choose_how_a_linear_branch_is_merged() {
    let repo = base_repo();
    let base = repo.head().unwrap();
    repo.git(&["switch", "-q", "-c", "topic"]).unwrap();
    repo.write("topic.txt", "topic\n").unwrap();
    let topic = repo.commit_all("Topic").unwrap();
    repo.git(&["switch", "-q", "main"]).unwrap();

    run(
        &repo,
        repo.merge_operation("topic", MergeMode::FastForwardOnly)
            .unwrap(),
    )
    .unwrap();
    assert_eq!(repo.head().unwrap(), topic);

    repo.git(&["reset", "-q", "--hard", &base.to_string()])
        .unwrap();
    run(
        &repo,
        repo.merge_operation("topic", MergeMode::NoFastForward)
            .unwrap(),
    )
    .unwrap();
    assert_eq!(parents(&repo, "HEAD"), 2);
    assert_eq!(rev(&repo, "HEAD^2"), topic.to_string());
    // Merging it again changes nothing, not even with a merge commit.
    let merged = repo.head().unwrap();
    run(
        &repo,
        repo.merge_operation("topic", MergeMode::NoFastForward)
            .unwrap(),
    )
    .unwrap();
    assert_eq!(repo.head().unwrap(), merged);

    repo.git(&["reset", "-q", "--hard", &base.to_string()])
        .unwrap();
    repo.git(&["config", "merge.ff", "false"]).unwrap();
    run(
        &repo,
        repo.merge_operation("topic", MergeMode::Default).unwrap(),
    )
    .unwrap();
    assert_eq!(parents(&repo, "HEAD"), 2);
}

#[test]
fn git_workflow_fast_forward_only_refuses_diverged_branches() {
    let repo = conflicting_branches();
    let ours = repo.head().unwrap();
    let index = std::fs::read(repo.location.git_dir.join("index")).unwrap();
    assert_refused(
        run(
            &repo,
            repo.merge_operation("other", MergeMode::FastForwardOnly)
                .unwrap(),
        ),
        "Can't fast-forward: the branches have diverged.",
    );
    assert_eq!(repo.head().unwrap(), ours);
    assert_eq!(
        std::fs::read(repo.location.git_dir.join("index")).unwrap(),
        index
    );
}

#[test]
fn git_workflow_merge_refuses_branches_that_moved_after_confirming() {
    let repo = base_repo();
    repo.git(&["switch", "-q", "-c", "topic"]).unwrap();
    repo.write("topic.txt", "topic\n").unwrap();
    repo.commit_all("Topic").unwrap();
    repo.git(&["switch", "-q", "main"]).unwrap();
    let main = repo.head().unwrap();
    let changed = "The branches changed. Review the merge again.";

    let merge = repo.merge_operation("topic", MergeMode::Default).unwrap();
    repo.git(&["switch", "-q", "topic"]).unwrap();
    repo.write("topic.txt", "more\n").unwrap();
    repo.commit_all("More topic").unwrap();
    repo.git(&["switch", "-q", "main"]).unwrap();
    assert_refused(run(&repo, merge), changed);

    // Another branch at the same commit isn't the confirmed target.
    let merge = repo.merge_operation("topic", MergeMode::Default).unwrap();
    repo.git(&["switch", "-q", "-c", "twin"]).unwrap();
    assert_refused(run(&repo, merge), changed);
    assert_eq!(repo.head().unwrap(), main);
    assert_eq!(rev(&repo, "main"), main.to_string());
}

#[test]
fn git_workflow_squash_conflicts_leave_no_merge_in_progress() {
    let repo = conflicting_branches();
    let ours = repo.head().unwrap();
    let result = run(
        &repo,
        repo.merge_operation("other", MergeMode::Squash).unwrap(),
    );
    assert_eq!(command_kind(result), CommandErrorKind::Conflict);
    assert_eq!(repo.head().unwrap(), ours);
    assert!(!repo.location.git_dir.join("MERGE_HEAD").exists());
    assert_eq!(
        load_snapshot(repo.workdir()).unwrap().state,
        SequenceState::Clean
    );
    let conflicted = load_status(repo.workdir()).unwrap().conflicted;
    assert_eq!(
        conflicted
            .iter()
            .map(|entry| entry.path.as_str())
            .collect::<Vec<_>>(),
        ["f.txt"]
    );
}

#[test]
fn git_workflow_squash_keeps_an_ignored_file_in_the_way() {
    let repo = base_repo();
    repo.git(&["switch", "-q", "-c", "topic"]).unwrap();
    repo.write("build.log", "from topic\n").unwrap();
    repo.git(&["add", "-f", "build.log"]).unwrap();
    repo.git(&["commit", "-q", "-m", "Track the log"]).unwrap();
    repo.git(&["switch", "-q", "main"]).unwrap();
    repo.write(".git/info/exclude", "*.log\n").unwrap();
    repo.write("build.log", "mine, ignored\n").unwrap();
    let result = run(
        &repo,
        repo.merge_operation("topic", MergeMode::Squash).unwrap(),
    );
    assert!(result.is_err(), "{result:?}");
    assert_eq!(repo.read("build.log").unwrap(), "mine, ignored\n");
    assert!(
        repo.git(&["diff", "--cached", "--name-only"])
            .unwrap()
            .trim()
            .is_empty()
    );
}

#[test]
fn git_workflow_merge_takes_the_branch_when_a_tag_has_its_name() {
    let repo = base_repo();
    let base = repo.head().unwrap();
    repo.git(&["tag", "topic", &base.to_string()]).unwrap();
    repo.git(&["switch", "-q", "-c", "topic"]).unwrap();
    repo.write("topic.txt", "topic\n").unwrap();
    let topic = repo.commit_all("Topic").unwrap();
    repo.git(&["switch", "-q", "main"]).unwrap();
    repo.write("main.txt", "main\n").unwrap();
    repo.commit_all("Main").unwrap();
    run(
        &repo,
        repo.merge_operation("topic", MergeMode::Default).unwrap(),
    )
    .unwrap();
    assert_eq!(rev(&repo, "HEAD^2"), topic.to_string());
}

fn format_flag(format: ryft_git::ObjectFormat) -> &'static str {
    match format {
        ryft_git::ObjectFormat::Sha1 => "--object-format=sha1",
        ryft_git::ObjectFormat::Sha256 => "--object-format=sha256",
    }
}

/// Every ref with the subjects of the commits it reaches and, for an
/// annotated tag, its message: what a conversion must keep, minus the IDs.
fn history_by_ref(repo: &TestRepo) -> Vec<(String, String)> {
    let refs = repo
        .git(&[
            "for-each-ref",
            "--format=%(refname) %(objecttype) %(contents:subject)",
        ])
        .unwrap();
    refs.lines()
        .map(|line| {
            let name = line.split(' ').next().unwrap();
            (line.to_string(), subjects(repo, name).join(" < "))
        })
        .collect()
}

/// `git diff` with `args`, without the `index` lines that name blob IDs.
fn diff_without_ids(repo: &TestRepo, args: &[&str]) -> String {
    let mut arguments = vec!["diff"];
    arguments.extend(args);
    repo.git(&arguments)
        .unwrap()
        .lines()
        .filter(|line| !line.starts_with("index "))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn convert_object_format_keeps_refs_stashes_and_uncommitted_work() {
    let repo = base_repo();
    let remote = repo.bare_remote().unwrap();
    repo.git(&["push", "-q", "-u", "origin", "main"]).unwrap();
    repo.git(&["switch", "-q", "-c", "topic"]).unwrap();
    repo.write("topic.txt", "topic\n").unwrap();
    repo.commit_all("Topic").unwrap();
    repo.git(&["switch", "-q", "main"]).unwrap();
    repo.write("main.txt", "main\n").unwrap();
    repo.commit_all("Main").unwrap();
    repo.git(&["merge", "-q", "--no-ff", "topic", "-m", "Merge topic"])
        .unwrap();
    repo.git(&["tag", "-a", "v1", "-m", "Release one"]).unwrap();
    repo.git(&["tag", "light", "topic"]).unwrap();
    repo.write("modified.txt", "first stash\n").unwrap();
    repo.git(&["stash", "push", "-q", "-m", "older"]).unwrap();
    repo.write("partial.txt", "second stash\n").unwrap();
    repo.git(&["stash", "push", "-q", "-m", "newer"]).unwrap();
    repo.write("modified.txt", "staged\n").unwrap();
    repo.git(&["add", "modified.txt"]).unwrap();
    repo.write("modified.txt", "staged, then edited\n").unwrap();
    repo.write("partial.txt", "unstaged\n").unwrap();
    repo.write("untracked.txt", "untracked\n").unwrap();

    let before = ryft_git::object_format(repo.workdir()).unwrap();
    // Remote branches name commits in the old format; the next fetch from a
    // remote of the new format brings them back.
    let history: Vec<_> = history_by_ref(&repo)
        .into_iter()
        .filter(|(name, _)| !name.starts_with("refs/remotes/"))
        .collect();
    let stashes = repo.git(&["stash", "list", "--format=%gs"]).unwrap();
    let stash_files = repo
        .git(&["stash", "show", "--name-only", "stash@{1}"])
        .unwrap();
    let staged = diff_without_ids(&repo, &["--cached"]);
    let unstaged = diff_without_ids(&repo, &[]);
    assert!(staged.contains("+staged") && unstaged.contains("+unstaged"));

    run(
        &repo,
        Operation::ConvertObjectFormat(ryft_git::other_object_format(before)),
    )
    .unwrap();

    let after = ryft_git::object_format(repo.workdir()).unwrap();
    assert_eq!(after, ryft_git::other_object_format(before));
    assert_eq!(history_by_ref(&repo), history);
    assert_eq!(
        repo.git(&["stash", "list", "--format=%gs"]).unwrap(),
        stashes
    );
    assert_eq!(
        repo.git(&["stash", "show", "--name-only", "stash@{1}"])
            .unwrap(),
        stash_files
    );
    assert_eq!(diff_without_ids(&repo, &["--cached"]), staged);
    assert_eq!(diff_without_ids(&repo, &[]), unstaged);
    assert_eq!(repo.read("untracked.txt").unwrap(), "untracked\n");
    assert_eq!(current_branch(&repo), "main");
    assert_eq!(
        repo.git(&["config", "--get-regexp", "^branch\\.main\\."])
            .unwrap(),
        "branch.main.remote origin\nbranch.main.merge refs/heads/main\n"
    );
    assert_eq!(
        repo.git(&["remote", "get-url", "origin"]).unwrap().trim(),
        remote.remote_url()
    );
    assert!(repo.head().unwrap().to_string().len() > 7);
    repo.git(&["fsck", "--no-progress", "--strict"]).unwrap();
    let backup = repo.location.git_dir.join(match before {
        ryft_git::ObjectFormat::Sha1 => "sha1-backup",
        ryft_git::ObjectFormat::Sha256 => "sha256-backup",
    });
    assert!(backup.join("HEAD").is_file(), "{}", backup.display());
    assert!(!repo.workdir().join(".git-ryft-convert").exists());
    assert!(
        repo.git(&["for-each-ref", "refs/ryft-convert"])
            .unwrap()
            .is_empty()
    );
    let snapshot = load_snapshot(repo.workdir()).unwrap();
    assert_eq!(snapshot.stashes.len(), 2);
}

#[test]
fn convert_object_format_refuses_submodules_and_changes_nothing() {
    let (repo, _library) = repo_with_submodule();
    let format = ryft_git::object_format(repo.workdir()).unwrap();
    let head = repo.head().unwrap();
    let check = ryft_git::check_conversion(&repo.location).unwrap();
    assert!(check.refusal.as_deref().unwrap().contains("submodules"));

    let error = run(
        &repo,
        Operation::ConvertObjectFormat(ryft_git::other_object_format(format)),
    )
    .unwrap_err();
    assert!(matches!(&error, GitError::Invalid(text) if text.contains("submodules")));
    assert_eq!(ryft_git::object_format(repo.workdir()).unwrap(), format);
    assert_eq!(repo.head().unwrap(), head);
    assert!(!repo.workdir().join(".git-ryft-convert").exists());
}

/// A local repository pushing to a new remote of the other format that was
/// created with its own first commit, like a GitHub repository with a README.
#[test]
fn git_workflow_publish_to_a_remote_of_the_other_format() {
    let repo = base_repo();
    let local = ryft_git::object_format(repo.workdir()).unwrap();
    let parent = tempfile::tempdir().unwrap();
    let path = parent.path().join("remote.git");
    repo.git_in(
        parent.path(),
        &[
            "init",
            "-q",
            "--bare",
            format_flag(ryft_git::other_object_format(local)),
            &path.display().to_string(),
        ],
    )
    .unwrap();
    let url = file_url(&path);
    // Pushed from a repository of its own: cloning an empty SHA-256
    // repository needs Git 2.41.
    let github = parent.path().join("github");
    repo.git_in(
        parent.path(),
        &[
            "init",
            "-q",
            format_flag(ryft_git::other_object_format(local)),
            &github.display().to_string(),
        ],
    )
    .unwrap();
    std::fs::write(github.join("README.md"), "# App\n").unwrap();
    repo.git_in(&github, &["add", "README.md"]).unwrap();
    repo.git_in(&github, &["commit", "-q", "-m", "Initial commit"])
        .unwrap();
    repo.git_in(&github, &["push", "-q", &url, "HEAD:refs/heads/main"])
        .unwrap();
    repo.git(&["remote", "add", "origin", &url]).unwrap();

    let push = Operation::Push {
        remote: "origin".into(),
        local_branch: "main".into(),
        remote_branch: "main".into(),
        set_upstream: true,
        expected_local: None,
    };
    assert_eq!(
        command_kind(run(&repo, push.clone())),
        CommandErrorKind::HashMismatch
    );
    assert_eq!(
        command_kind(run(&repo, Operation::Fetch)),
        CommandErrorKind::HashMismatch
    );

    let remote = ryft_git::other_object_format(local);
    run(&repo, Operation::ConvertObjectFormat(remote)).unwrap();
    // A second click finds nothing left to convert.
    assert!(matches!(
        run(&repo, Operation::ConvertObjectFormat(remote)),
        Err(GitError::Invalid(text)) if text.contains("already uses")
    ));
    run(&repo, Operation::Fetch).unwrap();
    let pull = |allow_unrelated| Operation::PullFrom {
        remote: "origin".into(),
        branch: "main".into(),
        strategy: PullStrategy::FastForwardIfPossible,
        allow_unrelated,
    };
    assert_eq!(
        command_kind(run(&repo, pull(false))),
        CommandErrorKind::UnrelatedHistories
    );
    run(&repo, pull(true)).unwrap();
    assert_eq!(repo.read("README.md").unwrap(), "# App\n");
    assert_eq!(repo.read("modified.txt").unwrap(), "one\n");
    assert_eq!(parents(&repo, "HEAD"), 2);

    run(&repo, push).unwrap();
    assert_eq!(rev(&repo, "origin/main"), repo.head().unwrap().to_string());
    assert_eq!(
        repo.git(&["rev-parse", "--abbrev-ref", "main@{upstream}"])
            .unwrap()
            .trim(),
        "origin/main"
    );
}
