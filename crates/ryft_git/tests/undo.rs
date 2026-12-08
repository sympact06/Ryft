use ryft_git::{
    GitError, MergeMode, Oid, Operation, OperationOutcome, ResetMode, RestoreContent,
    RestorePreview, RunOptions, SwitchTarget, UndoEntry, clear_undo_pins, prepare_undo,
    preview_file_restore, release_undo_pins, test_support::TestRepo,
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
        .map(|output| ryft_git::parse_oid(output.trim()).unwrap())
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
        repo.merge_operation("other", MergeMode::Default).unwrap(),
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

fn assert_refused(result: Result<OperationOutcome, GitError>) {
    match result {
        Err(GitError::Invalid(message)) => assert!(message.contains("changed since"), "{message}"),
        other => panic!("unexpected result {other:?}"),
    }
}

fn hard_reset(repo: &TestRepo, target: Oid) -> UndoEntry {
    run(
        repo,
        Operation::Reset {
            target: target.to_string(),
            mode: ResetMode::Hard,
            expected: None,
        },
    )
    .unwrap()
}

fn pins(repo: &TestRepo) -> Vec<String> {
    repo.git(&["for-each-ref", "--format=%(refname)", "refs/ryft/"])
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect()
}

#[test]
fn hard_reset_redo_keeps_edits_made_after_undo() {
    let repo = committed_repo();
    let first = repo.head().unwrap();
    repo.write("a.txt", "two\n").unwrap();
    let second = repo.commit_all("Second").unwrap();
    let entry = hard_reset(&repo, first);
    undo(&repo, &entry).unwrap();

    repo.write("a.txt", "edited\n").unwrap();
    assert_refused(redo(&repo, &entry));
    assert_eq!(repo.head().unwrap(), second);
    assert_eq!(repo.read("a.txt").unwrap(), "edited\n");

    // Staging the edit doesn't make it safe to throw away either.
    repo.git(&["add", "a.txt"]).unwrap();
    assert_refused(redo(&repo, &entry));
    assert_eq!(repo.read("a.txt").unwrap(), "edited\n");
}

#[test]
fn hard_reset_redo_keeps_edits_to_restored_changes() {
    let repo = committed_repo();
    let first = repo.head().unwrap();
    repo.write("a.txt", "two\n").unwrap();
    let second = repo.commit_all("Second").unwrap();
    repo.write("a.txt", "local\n").unwrap();
    let entry = hard_reset(&repo, first);
    undo(&repo, &entry).unwrap();
    assert_eq!(repo.read("a.txt").unwrap(), "local\n");

    repo.write("a.txt", "local, edited\n").unwrap();
    assert_refused(redo(&repo, &entry));
    assert_eq!(repo.head().unwrap(), second);
    assert_eq!(repo.read("a.txt").unwrap(), "local, edited\n");
}

#[test]
fn hard_reset_undo_and_redo_keep_untracked_files() {
    let repo = committed_repo();
    let first = repo.head().unwrap();
    repo.write("b.txt", "tracked\n").unwrap();
    repo.write("dir/x.txt", "x\n").unwrap();
    let second = repo.commit_all("Second").unwrap();
    let back = hard_reset(&repo, first);
    assert!(!repo.workdir().join("b.txt").exists());

    // An untracked file where undo would put a tracked one.
    repo.write("b.txt", "mine\n").unwrap();
    assert_refused(undo(&repo, &back));
    assert_eq!(repo.head().unwrap(), first);
    assert_eq!(repo.read("b.txt").unwrap(), "mine\n");
    std::fs::remove_file(repo.workdir().join("b.txt")).unwrap();

    // An untracked file where undo needs a directory.
    repo.write("dir", "mine\n").unwrap();
    assert_refused(undo(&repo, &back));
    assert_eq!(repo.read("dir").unwrap(), "mine\n");
    std::fs::remove_file(repo.workdir().join("dir")).unwrap();

    undo(&repo, &back).unwrap();
    assert_eq!(repo.head().unwrap(), second);

    // Resetting forward, then redoing over an untracked file.
    repo.git(&["reset", "-q", "--hard", &first.to_string()])
        .unwrap();
    let forward = hard_reset(&repo, second);
    undo(&repo, &forward).unwrap();
    assert_eq!(repo.head().unwrap(), first);
    repo.write("b.txt", "mine again\n").unwrap();
    assert_refused(redo(&repo, &forward));
    assert_eq!(repo.head().unwrap(), first);
    assert_eq!(repo.read("b.txt").unwrap(), "mine again\n");
}

#[test]
fn discard_refuses_when_a_file_is_too_large_to_keep() {
    let repo = committed_repo();
    repo.write("a.txt", "changed\n").unwrap();
    let big = std::fs::File::create(repo.workdir().join("big.bin")).unwrap();
    let size = 256 * 1024 * 1024 + 1;
    big.set_len(size).unwrap();
    drop(big);

    let operation = Operation::Discard {
        tracked: vec!["a.txt".into()],
        untracked: vec!["big.bin".into()],
    };
    match prepare_undo(&repo.git, &repo.location, &repo.context(), &operation) {
        Err(GitError::Invalid(message)) => {
            assert!(message.contains("big.bin"), "{message}");
            assert!(message.contains("didn't discard anything"), "{message}");
        }
        Err(error) => panic!("unexpected error {error:?}"),
        Ok(_) => panic!("discard wasn't refused"),
    }
    assert_eq!(repo.read("a.txt").unwrap(), "changed\n");
    let metadata = std::fs::metadata(repo.workdir().join("big.bin")).unwrap();
    assert_eq!(metadata.len(), size);
}

#[cfg(unix)]
#[test]
fn discard_undo_restores_modes_and_links_in_place() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let repo = committed_repo();
    let tool = repo.workdir().join("tool.sh");
    let link = repo.workdir().join("link");
    repo.write("tool.sh", "echo one\n").unwrap();
    std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
    symlink("a.txt", &link).unwrap();
    repo.commit_all("Tool").unwrap();
    repo.write("tool.sh", "echo two\n").unwrap();
    std::fs::remove_file(&link).unwrap();
    symlink("elsewhere", &link).unwrap();

    let entry = run(
        &repo,
        Operation::Discard {
            tracked: vec!["tool.sh".into(), "link".into()],
            untracked: Vec::new(),
        },
    )
    .unwrap();
    assert_eq!(repo.read("tool.sh").unwrap(), "echo one\n");

    undo(&repo, &entry).unwrap();
    assert_eq!(repo.read("tool.sh").unwrap(), "echo two\n");
    let mode = std::fs::metadata(&tool).unwrap().permissions().mode();
    assert_eq!(mode & 0o111, 0o111);
    assert_eq!(
        std::fs::read_link(&link).unwrap(),
        std::path::Path::new("elsewhere")
    );
    let leftovers: Vec<_> = std::fs::read_dir(repo.workdir())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .filter(|name| name.to_string_lossy().starts_with(".ryft-undo-"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

#[test]
fn pinned_objects_survive_gc_until_released() {
    let repo = committed_repo();
    let first = repo.head().unwrap();
    repo.write("a.txt", "two\n").unwrap();
    let second = repo.commit_all("Second").unwrap();
    repo.write("a.txt", "local\n").unwrap();
    let reset = hard_reset(&repo, first);
    repo.write("b.txt", "untracked\n").unwrap();
    let discard = run(
        &repo,
        Operation::Discard {
            tracked: Vec::new(),
            untracked: vec!["b.txt".into()],
        },
    )
    .unwrap();
    assert!(!pins(&repo).is_empty());

    repo.git(&["reflog", "expire", "--expire=now", "--all"])
        .unwrap();
    repo.git(&["gc", "-q", "--prune=now"]).unwrap();

    undo(&repo, &discard).unwrap();
    assert_eq!(repo.read("b.txt").unwrap(), "untracked\n");
    std::fs::remove_file(repo.workdir().join("b.txt")).unwrap();
    undo(&repo, &reset).unwrap();
    assert_eq!(repo.head().unwrap(), second);
    assert_eq!(repo.read("a.txt").unwrap(), "local\n");

    release_undo_pins(repo.workdir(), std::slice::from_ref(&discard)).unwrap();
    assert!(!pins(&repo).is_empty());
    clear_undo_pins(repo.workdir()).unwrap();
    assert!(pins(&repo).is_empty());
}

fn run_result(repo: &TestRepo, operation: &Operation) -> Result<OperationOutcome, GitError> {
    operation.run(
        &repo.git,
        &repo.location,
        &repo.context(),
        RunOptions::default(),
    )
}

fn preview(repo: &TestRepo, oid: Oid, source: &str, path: &str) -> RestorePreview {
    preview_file_restore(repo.workdir(), oid, source, path, false).unwrap()
}

fn staged_text(repo: &TestRepo, path: &str) -> String {
    repo.git(&["show", &format!(":{path}")]).unwrap()
}

fn assert_refused_as_changed(result: Result<OperationOutcome, GitError>) {
    match result {
        Err(GitError::Invalid(message)) => {
            assert_eq!(message, "The file changed. Review the restore again.")
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
}

/// `old.txt` in commit A, renamed to `new.txt` since, with `staged` in the
/// index and `local` in the working copy.
fn renamed_file() -> (TestRepo, Oid) {
    let repo = TestRepo::new().unwrap();
    repo.write("old.txt", "from A\n").unwrap();
    let version = repo.commit_all("A").unwrap();
    repo.git(&["mv", "old.txt", "new.txt"]).unwrap();
    repo.commit_all("Rename").unwrap();
    repo.write("new.txt", "staged\n").unwrap();
    repo.git(&["add", "new.txt"]).unwrap();
    repo.write("new.txt", "local\n").unwrap();
    (repo, version)
}

#[test]
fn git_workflow_restore_writes_an_older_version_unstaged_and_undoes() {
    let (repo, version) = renamed_file();
    let head = repo.head().unwrap();
    let shown = preview(&repo, version, "old.txt", "new.txt");
    let RestoreContent::Text(patch) = &shown.content else {
        panic!("expected a text patch, got {:?}", shown.content);
    };
    let patch = String::from_utf8_lossy(patch);
    assert!(patch.contains("-local"), "{patch}");
    assert!(patch.contains("+from A"), "{patch}");

    let entry = run(&repo, shown.operation.clone()).unwrap();
    assert_eq!(repo.read("new.txt").unwrap(), "from A\n");
    assert_eq!(staged_text(&repo, "new.txt"), "staged\n");
    assert!(!repo.workdir().join("old.txt").exists());
    assert_eq!(repo.head().unwrap(), head);

    undo(&repo, &entry).unwrap();
    assert_eq!(repo.read("new.txt").unwrap(), "local\n");
    redo(&repo, &entry).unwrap();
    assert_eq!(repo.read("new.txt").unwrap(), "from A\n");
    assert_eq!(staged_text(&repo, "new.txt"), "staged\n");
}

#[test]
fn git_workflow_restore_refuses_a_file_or_index_that_changed_after_the_preview() {
    let (repo, version) = renamed_file();
    let shown = preview(&repo, version, "old.txt", "new.txt");
    repo.write("new.txt", "edited after the preview\n").unwrap();
    assert_refused_as_changed(run_result(&repo, &shown.operation));
    assert_eq!(repo.read("new.txt").unwrap(), "edited after the preview\n");

    let shown = preview(&repo, version, "old.txt", "new.txt");
    repo.git(&["add", "new.txt"]).unwrap();
    assert_refused_as_changed(run_result(&repo, &shown.operation));
    assert_eq!(repo.read("new.txt").unwrap(), "edited after the preview\n");
    assert_eq!(staged_text(&repo, "new.txt"), "edited after the preview\n");
}

#[test]
fn git_workflow_restore_brings_back_a_missing_file_and_refuses_a_deletion() {
    let repo = TestRepo::new().unwrap();
    repo.write("dir/a.txt", "kept\n").unwrap();
    let version = repo.commit_all("Add").unwrap();
    std::fs::remove_dir_all(repo.workdir().join("dir")).unwrap();
    let shown = preview(&repo, version, "dir/a.txt", "dir/a.txt");
    assert_eq!(shown.working, None);
    run(&repo, shown.operation).unwrap();
    assert_eq!(repo.read("dir/a.txt").unwrap(), "kept\n");

    repo.git(&["rm", "-q", "dir/a.txt"]).unwrap();
    let deletion = repo.commit_all("Delete").unwrap();
    match preview_file_restore(repo.workdir(), deletion, "dir/a.txt", "dir/a.txt", false) {
        Err(GitError::Invalid(message)) => {
            assert_eq!(message, "This file does not exist at this commit.")
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
    assert!(!repo.workdir().join("dir/a.txt").exists());
}

#[test]
fn git_workflow_restore_uses_checkout_line_endings_and_keeps_binary_bytes() {
    let repo = TestRepo::new().unwrap();
    repo.write(".gitattributes", "*.txt text eol=crlf\n")
        .unwrap();
    repo.write("notes.txt", "one\r\ntwo\r\n").unwrap();
    let bytes = [0u8, 1, 2, 255, b'\n', 0];
    std::fs::write(repo.workdir().join("data.bin"), bytes).unwrap();
    let version = repo.commit_all("Add").unwrap();
    repo.write("notes.txt", "changed\r\n").unwrap();
    std::fs::write(repo.workdir().join("data.bin"), [9u8, 9, 0]).unwrap();
    repo.commit_all("Change").unwrap();

    run(
        &repo,
        preview(&repo, version, "notes.txt", "notes.txt").operation,
    )
    .unwrap();
    assert_eq!(
        std::fs::read(repo.workdir().join("notes.txt")).unwrap(),
        b"one\r\ntwo\r\n"
    );

    let shown = preview(&repo, version, "data.bin", "data.bin");
    assert_eq!(shown.content, RestoreContent::Binary);
    assert_eq!(shown.version.bytes, bytes.len() as u64);
    let entry = run(&repo, shown.operation).unwrap();
    assert_eq!(
        std::fs::read(repo.workdir().join("data.bin")).unwrap(),
        bytes
    );
    undo(&repo, &entry).unwrap();
    assert_eq!(
        std::fs::read(repo.workdir().join("data.bin")).unwrap(),
        [9u8, 9, 0]
    );
}

#[cfg(unix)]
#[test]
fn git_workflow_restore_brings_back_the_file_mode() {
    use std::os::unix::fs::PermissionsExt as _;

    use ryft_git::RestoreFileKind;

    let repo = TestRepo::new().unwrap();
    repo.write("run.sh", "echo hi\n").unwrap();
    let script = repo.workdir().join("run.sh");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let version = repo.commit_all("Add script").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o644)).unwrap();
    repo.commit_all("Not executable").unwrap();

    let shown = preview(&repo, version, "run.sh", "run.sh");
    assert_eq!(shown.version.kind, RestoreFileKind::Executable);
    assert_eq!(
        shown.working.map(|side| side.kind),
        Some(RestoreFileKind::Regular)
    );
    let RestoreContent::Text(patch) = &shown.content else {
        panic!("expected a mode-only patch, got {:?}", shown.content);
    };
    assert!(String::from_utf8_lossy(patch).contains("new mode 100755"));
    run(&repo, shown.operation).unwrap();
    let mode = std::fs::metadata(&script).unwrap().permissions().mode();
    assert_ne!(mode & 0o111, 0);
}

#[cfg(unix)]
#[test]
fn git_workflow_restore_refuses_a_path_through_a_link() {
    let repo = TestRepo::new().unwrap();
    repo.write("sub/a.txt", "committed\n").unwrap();
    let version = repo.commit_all("Add").unwrap();
    let shown = preview(&repo, version, "sub/a.txt", "sub/a.txt");
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("a.txt"), "outside\n").unwrap();
    std::fs::remove_dir_all(repo.workdir().join("sub")).unwrap();
    std::os::unix::fs::symlink(outside.path(), repo.workdir().join("sub")).unwrap();

    assert!(matches!(
        preview_file_restore(repo.workdir(), version, "sub/a.txt", "sub/a.txt", false),
        Err(GitError::Invalid(_))
    ));
    assert!(matches!(
        run_result(&repo, &shown.operation),
        Err(GitError::Invalid(_))
    ));
    assert_eq!(
        std::fs::read_to_string(outside.path().join("a.txt")).unwrap(),
        "outside\n"
    );
}

#[test]
fn git_workflow_restore_keeps_the_file_when_the_checkout_filter_fails() {
    let repo = TestRepo::new().unwrap();
    repo.write("a.txt", "committed\n").unwrap();
    let version = repo.commit_all("Add").unwrap();
    repo.write("a.txt", "local\n").unwrap();
    repo.write(".gitattributes", "a.txt filter=broken\n")
        .unwrap();
    for (key, value) in [
        ("filter.broken.smudge", "false"),
        ("filter.broken.clean", "cat"),
        ("filter.broken.required", "true"),
    ] {
        repo.git(&["config", key, value]).unwrap();
    }
    let index_before = std::fs::read(repo.location.git_dir.join("index")).unwrap();
    let shown = preview(&repo, version, "a.txt", "a.txt");
    assert!(run_result(&repo, &shown.operation).is_err());
    assert_eq!(repo.read("a.txt").unwrap(), "local\n");
    assert_eq!(
        std::fs::read(repo.location.git_dir.join("index")).unwrap(),
        index_before
    );
    let leftovers: Vec<_> = std::fs::read_dir(repo.workdir())
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().starts_with(".ryft-"))
        .collect();
    assert!(leftovers.is_empty());
}

/// `main` with `notes.txt`, and `topic` changing `a.txt` and adding
/// `topic.txt`; `notes.txt` has an unstaged edit the squash doesn't touch.
fn squashable() -> TestRepo {
    let repo = committed_repo();
    repo.write("notes.txt", "notes\n").unwrap();
    repo.commit_all("Notes").unwrap();
    repo.git(&["switch", "-q", "-c", "topic"]).unwrap();
    repo.write("a.txt", "one\ntopic\n").unwrap();
    repo.write("topic.txt", "topic\n").unwrap();
    repo.commit_all("Topic one").unwrap();
    repo.write("topic.txt", "topic\nmore\n").unwrap();
    repo.commit_all("Topic two").unwrap();
    repo.git(&["switch", "-q", "main"]).unwrap();
    repo.write("notes.txt", "my unstaged notes\n").unwrap();
    repo
}

#[test]
fn git_workflow_squash_stages_the_branch_and_undoes_only_its_paths() {
    let repo = squashable();
    let head = repo.head().unwrap();
    let squash_message = repo.location.git_dir.join("SQUASH_MSG");
    let entry = run(
        &repo,
        repo.merge_operation("topic", MergeMode::Squash).unwrap(),
    )
    .unwrap();
    assert!(!entry.moves_head());
    assert_eq!(repo.head().unwrap(), head);
    assert_eq!(staged_paths(&repo), ["a.txt", "topic.txt"]);
    assert_eq!(repo.read("topic.txt").unwrap(), "topic\nmore\n");
    assert_eq!(repo.read("notes.txt").unwrap(), "my unstaged notes\n");
    assert!(squash_message.exists());

    undo(&repo, &entry).unwrap();
    assert!(staged_paths(&repo).is_empty());
    assert_eq!(repo.read("a.txt").unwrap(), "one\n");
    assert!(!repo.workdir().join("topic.txt").exists());
    assert_eq!(repo.read("notes.txt").unwrap(), "my unstaged notes\n");
    assert!(!squash_message.exists());
    assert_eq!(repo.head().unwrap(), head);

    redo(&repo, &entry).unwrap();
    assert_eq!(staged_paths(&repo), ["a.txt", "topic.txt"]);
    assert_eq!(repo.read("notes.txt").unwrap(), "my unstaged notes\n");
    assert!(squash_message.exists());
}

#[test]
fn git_workflow_squash_refuses_staged_work_and_records_nothing_when_up_to_date() {
    let repo = squashable();
    repo.git(&["add", "notes.txt"]).unwrap();
    let operation = repo.merge_operation("topic", MergeMode::Squash).unwrap();
    assert!(matches!(
        run_result(&repo, &operation),
        Err(GitError::Invalid(_))
    ));
    assert_eq!(staged_paths(&repo), ["notes.txt"]);
    repo.git(&["commit", "-q", "-m", "Notes"]).unwrap();

    // `main` already has everything of `old`.
    repo.git(&["branch", "old", "HEAD~1"]).unwrap();
    let entry = run(
        &repo,
        repo.merge_operation("old", MergeMode::Squash).unwrap(),
    );
    assert!(entry.is_none());
    assert!(staged_paths(&repo).is_empty());
}

#[test]
fn git_workflow_squash_undo_refuses_a_squashed_path_edited_since() {
    let repo = squashable();
    let entry = run(
        &repo,
        repo.merge_operation("topic", MergeMode::Squash).unwrap(),
    )
    .unwrap();
    repo.write("topic.txt", "edited after the squash\n")
        .unwrap();
    assert!(undo(&repo, &entry).is_err());
    assert_eq!(repo.read("topic.txt").unwrap(), "edited after the squash\n");
    assert_eq!(staged_paths(&repo), ["a.txt", "topic.txt"]);

    // Back as the squash left it, undo works; an untracked file where redo
    // would put one stops redo.
    // An older modification time makes the index's stat of the path stale
    // every time, as a slower rewrite would.
    repo.write("topic.txt", "topic\nmore\n").unwrap();
    std::fs::File::options()
        .write(true)
        .open(repo.workdir().join("topic.txt"))
        .unwrap()
        .set_modified(
            std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000),
        )
        .unwrap();
    undo(&repo, &entry).unwrap();
    repo.write("topic.txt", "untracked since\n").unwrap();
    assert!(redo(&repo, &entry).is_err());
    assert_eq!(repo.read("topic.txt").unwrap(), "untracked since\n");
    assert!(staged_paths(&repo).is_empty());
}
