use ryft_git::{
    GitError, Oid, Operation, OperationOutcome, ResetMode, RunOptions, SwitchTarget, UndoEntry,
    prepare_undo, test_support::TestRepo,
};

fn run(repo: &TestRepo, operation: Operation) -> Option<UndoEntry> {
    let pending = prepare_undo(&repo.git, &repo.location, &repo.context(), &operation).unwrap();
    operation
        .run(
            &repo.git,
            &repo.location,
            &repo.context(),
            RunOptions::default(),
        )
        .unwrap();
    pending.and_then(|pending| pending.finish(&repo.location).unwrap())
}

fn undo(repo: &TestRepo, entry: &UndoEntry) -> Result<OperationOutcome, GitError> {
    Operation::Undo(entry.clone()).run(
        &repo.git,
        &repo.location,
        &repo.context(),
        RunOptions::default(),
    )
}

fn redo(repo: &TestRepo, entry: &UndoEntry) -> Result<OperationOutcome, GitError> {
    Operation::Redo(entry.clone()).run(
        &repo.git,
        &repo.location,
        &repo.context(),
        RunOptions::default(),
    )
}

fn rev_parse(repo: &TestRepo, revision: &str) -> Option<Oid> {
    repo.git(&["rev-parse", "--verify", "-q", revision])
        .ok()
        .map(|output| Oid::from_str(output.trim()).unwrap())
}

fn current_branch(repo: &TestRepo) -> String {
    repo.git(&["branch", "--show-current"])
        .unwrap()
        .trim()
        .to_string()
}

fn staged_paths(repo: &TestRepo) -> Vec<String> {
    repo.git(&["diff", "--cached", "--name-only"])
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect()
}

fn committed_repo() -> TestRepo {
    let repo = TestRepo::new().unwrap();
    repo.write("a.txt", "one\n").unwrap();
    repo.commit_all("Initial").unwrap();
    repo
}

#[test]
fn commit_undo_and_redo() {
    let repo = committed_repo();
    let first = repo.head().unwrap();
    repo.write("a.txt", "two\n").unwrap();
    repo.git(&["add", "a.txt"]).unwrap();
    let entry = run(
        &repo,
        Operation::Commit {
            message: "Second".into(),
            amend: false,
        },
    )
    .unwrap();
    assert_eq!(entry.label(), "Commit");
    assert!(entry.moves_head());
    let second = repo.head().unwrap();
    assert_ne!(first, second);

    undo(&repo, &entry).unwrap();
    assert_eq!(repo.head().unwrap(), first);
    assert_eq!(staged_paths(&repo), ["a.txt"]);
    assert_eq!(repo.read("a.txt").unwrap(), "two\n");

    redo(&repo, &entry).unwrap();
    assert_eq!(repo.head().unwrap(), second);
    assert!(staged_paths(&repo).is_empty());
}

#[test]
fn amend_undo_restores_the_old_commit() {
    let repo = committed_repo();
    let original = repo.head().unwrap();
    repo.write("b.txt", "bee\n").unwrap();
    repo.git(&["add", "b.txt"]).unwrap();
    let entry = run(
        &repo,
        Operation::Commit {
            message: "Amended".into(),
            amend: true,
        },
    )
    .unwrap();
    assert_ne!(repo.head().unwrap(), original);

    undo(&repo, &entry).unwrap();
    assert_eq!(repo.head().unwrap(), original);
    assert_eq!(staged_paths(&repo), ["b.txt"]);
}

#[test]
fn first_commit_undo_leaves_the_branch_unborn() {
    let repo = TestRepo::new().unwrap();
    repo.write("a.txt", "one\n").unwrap();
    repo.git(&["add", "a.txt"]).unwrap();
    let entry = run(
        &repo,
        Operation::Commit {
            message: "Initial".into(),
            amend: false,
        },
    )
    .unwrap();
    let commit = repo.head().unwrap();

    undo(&repo, &entry).unwrap();
    assert_eq!(rev_parse(&repo, "refs/heads/main"), None);
    assert_eq!(current_branch(&repo), "main");
    let status = repo.git(&["status", "--porcelain"]).unwrap();
    assert_eq!(status.trim(), "A  a.txt");

    redo(&repo, &entry).unwrap();
    assert_eq!(repo.head().unwrap(), commit);
}

#[test]
fn hard_reset_undo_restores_head_and_modifications() {
    let repo = committed_repo();
    let first = repo.head().unwrap();
    repo.write("a.txt", "two\n").unwrap();
    let second = repo.commit_all("Second").unwrap();
    repo.write("a.txt", "local\n").unwrap();

    let entry = run(
        &repo,
        Operation::Reset {
            target: first.to_string(),
            mode: ResetMode::Hard,
            expected: None,
        },
    )
    .unwrap();
    assert_eq!(repo.head().unwrap(), first);
    assert_eq!(repo.read("a.txt").unwrap(), "one\n");

    undo(&repo, &entry).unwrap();
    assert_eq!(repo.head().unwrap(), second);
    assert_eq!(repo.read("a.txt").unwrap(), "local\n");

    redo(&repo, &entry).unwrap();
    assert_eq!(repo.head().unwrap(), first);
    assert_eq!(repo.read("a.txt").unwrap(), "one\n");
}

#[test]
fn discard_undo_restores_files_byte_for_byte() {
    let repo = committed_repo();
    let tracked = b"two\r\n\xff\x00binary";
    let untracked = b"fresh\n";
    std::fs::write(repo.workdir().join("a.txt"), tracked).unwrap();
    std::fs::create_dir_all(repo.workdir().join("new")).unwrap();
    std::fs::write(repo.workdir().join("new/untracked.txt"), untracked).unwrap();

    let entry = run(
        &repo,
        Operation::Discard {
            tracked: vec!["a.txt".into()],
            untracked: vec!["new/untracked.txt".into()],
        },
    )
    .unwrap();
    assert!(!entry.moves_head());
    assert_eq!(repo.read("a.txt").unwrap(), "one\n");
    assert!(!repo.workdir().join("new/untracked.txt").exists());

    undo(&repo, &entry).unwrap();
    assert_eq!(
        std::fs::read(repo.workdir().join("a.txt")).unwrap(),
        tracked
    );
    assert_eq!(
        std::fs::read(repo.workdir().join("new/untracked.txt")).unwrap(),
        untracked
    );

    redo(&repo, &entry).unwrap();
    assert_eq!(repo.read("a.txt").unwrap(), "one\n");
    assert!(!repo.workdir().join("new/untracked.txt").exists());
}

#[test]
fn ignore_undo_removes_a_new_gitignore() {
    let repo = committed_repo();
    repo.write("build.log", "noise\n").unwrap();
    let entry = run(
        &repo,
        Operation::IgnorePath {
            pattern: "/build.log".into(),
        },
    )
    .unwrap();
    assert_eq!(entry.label(), "Ignore /build.log");
    assert_eq!(repo.read(".gitignore").unwrap(), "/build.log\n");

    undo(&repo, &entry).unwrap();
    assert!(!repo.workdir().join(".gitignore").exists());
    assert!(repo.workdir().join("build.log").exists());
}

#[test]
fn delete_branch_undo_restores_ref_and_upstream() {
    let repo = committed_repo();
    let _remote = repo.bare_remote().unwrap();
    repo.git(&["switch", "-q", "-c", "feature"]).unwrap();
    repo.write("feature.txt", "feature\n").unwrap();
    let feature = repo.commit_all("Feature").unwrap();
    repo.git(&["push", "-q", "-u", "origin", "feature"])
        .unwrap();
    repo.git(&["switch", "-q", "main"]).unwrap();

    let entry = run(
        &repo,
        Operation::DeleteBranch {
            name: "feature".into(),
            force: true,
            expected: None,
        },
    )
    .unwrap();
    assert_eq!(rev_parse(&repo, "refs/heads/feature"), None);

    undo(&repo, &entry).unwrap();
    assert_eq!(rev_parse(&repo, "refs/heads/feature"), Some(feature));
    assert_eq!(
        repo.git(&["config", "branch.feature.merge"])
            .unwrap()
            .trim(),
        "refs/heads/feature"
    );
    assert_eq!(
        repo.git(&["config", "branch.feature.remote"])
            .unwrap()
            .trim(),
        "origin"
    );

    redo(&repo, &entry).unwrap();
    assert_eq!(rev_parse(&repo, "refs/heads/feature"), None);
    assert!(repo.git(&["config", "branch.feature.merge"]).is_err());
}

#[test]
fn delete_annotated_tag_undo_restores_the_tag_object() {
    let repo = committed_repo();
    repo.git(&["tag", "-a", "v1", "-m", "Version one"]).unwrap();
    let tag = rev_parse(&repo, "refs/tags/v1").unwrap();
    assert_ne!(tag, repo.head().unwrap());

    let entry = run(&repo, Operation::DeleteTag { name: "v1".into() }).unwrap();
    assert_eq!(rev_parse(&repo, "refs/tags/v1"), None);

    undo(&repo, &entry).unwrap();
    assert_eq!(rev_parse(&repo, "refs/tags/v1"), Some(tag));
}

#[test]
fn stash_drop_undo_restores_the_entry() {
    let repo = committed_repo();
    repo.write("a.txt", "stashed\n").unwrap();
    repo.git(&["stash", "push", "-q", "-m", "saved"]).unwrap();
    let stash = rev_parse(&repo, "stash@{0}").unwrap();

    let entry = run(
        &repo,
        Operation::StashDrop {
            index: 0,
            expected: None,
        },
    )
    .unwrap();
    assert!(repo.git(&["stash", "list"]).unwrap().is_empty());

    undo(&repo, &entry).unwrap();
    assert_eq!(rev_parse(&repo, "stash@{0}"), Some(stash));
    assert!(repo.git(&["stash", "list"]).unwrap().contains("saved"));

    redo(&repo, &entry).unwrap();
    assert!(repo.git(&["stash", "list"]).unwrap().is_empty());
}

#[test]
fn switch_to_remote_branch_undo_and_redo() {
    let repo = committed_repo();
    let _remote = repo.bare_remote().unwrap();
    repo.git(&["switch", "-q", "-c", "topic"]).unwrap();
    repo.write("topic.txt", "topic\n").unwrap();
    let topic = repo.commit_all("Topic").unwrap();
    repo.git(&["push", "-q", "origin", "topic"]).unwrap();
    repo.git(&["switch", "-q", "main"]).unwrap();
    repo.git(&["branch", "-q", "-D", "topic"]).unwrap();
    repo.git(&["fetch", "-q", "origin"]).unwrap();

    let entry = run(
        &repo,
        Operation::Switch(SwitchTarget::Remote {
            remote: "origin".into(),
            branch: "topic".into(),
        }),
    )
    .unwrap();
    assert_eq!(current_branch(&repo), "topic");

    undo(&repo, &entry).unwrap();
    assert_eq!(current_branch(&repo), "main");
    assert_eq!(rev_parse(&repo, "refs/heads/topic"), None);

    redo(&repo, &entry).unwrap();
    assert_eq!(current_branch(&repo), "topic");
    assert_eq!(rev_parse(&repo, "refs/heads/topic"), Some(topic));
    assert_eq!(
        repo.git(&["config", "branch.topic.merge"]).unwrap().trim(),
        "refs/heads/topic"
    );
    assert_eq!(
        repo.git(&["config", "branch.topic.remote"]).unwrap().trim(),
        "origin"
    );
}

#[test]
fn merge_undo_returns_to_the_previous_head() {
    let repo = committed_repo();
    repo.git(&["switch", "-q", "-c", "other"]).unwrap();
    repo.write("other.txt", "other\n").unwrap();
    repo.commit_all("Other").unwrap();
    repo.git(&["switch", "-q", "main"]).unwrap();
    repo.write("main.txt", "main\n").unwrap();
    let before = repo.commit_all("Main").unwrap();

    let entry = run(
        &repo,
        Operation::Merge {
            reference: "other".into(),
        },
    )
    .unwrap();
    let merged = repo.head().unwrap();
    assert_ne!(merged, before);
    assert!(repo.workdir().join("other.txt").exists());

    undo(&repo, &entry).unwrap();
    assert_eq!(repo.head().unwrap(), before);
    assert!(!repo.workdir().join("other.txt").exists());

    redo(&repo, &entry).unwrap();
    assert_eq!(repo.head().unwrap(), merged);
}

#[test]
fn undo_refuses_when_the_repository_changed() {
    let repo = committed_repo();
    repo.write("a.txt", "two\n").unwrap();
    repo.git(&["add", "a.txt"]).unwrap();
    let entry = run(
        &repo,
        Operation::Commit {
            message: "Second".into(),
            amend: false,
        },
    )
    .unwrap();
    repo.write("a.txt", "three\n").unwrap();
    let latest = repo.commit_all("Third").unwrap();

    match undo(&repo, &entry) {
        Err(GitError::Invalid(message)) => assert!(message.contains("changed since")),
        other => panic!("unexpected result {other:?}"),
    }
    assert_eq!(repo.head().unwrap(), latest);
}
