#![cfg(feature = "compose-commits-preview")]

use std::{
    fs,
    sync::{Arc, atomic::AtomicBool},
};

use ryft_git::{
    ComposeGroup, ComposePlan, GitCli, Operation, OperationOutcome, RunOptions, compose_snapshot,
    discover_repository, prepare_undo, test_support::TestRepo,
};

fn fixture(linked: bool) -> (TestRepo, ComposePlan) {
    let mut repo = TestRepo::new().unwrap();
    if let Some(git) = std::env::var_os("RYFT_COMPOSE_TEST_GIT") {
        repo.git = GitCli::detect(Some(git.as_ref()), None).unwrap();
    }
    let source = (0..32)
        .map(|line| format!("original line {line}\n"))
        .collect::<String>();
    repo.write("app.txt", &source).unwrap();
    repo.commit_all("Initial").unwrap();
    if linked {
        let workdir = repo.dir.path().join("linked");
        repo.git(&[
            "worktree",
            "add",
            "-b",
            "feature",
            workdir.to_str().unwrap(),
        ])
        .unwrap();
        repo.location = discover_repository(&workdir).unwrap();
    }
    let staged = source
        .replace("original line 2\n", "refactored\n")
        .replace("original line 20\n", "fixed\n");
    repo.write("app.txt", &staged).unwrap();
    repo.write("test.txt", "regression case\n").unwrap();
    repo.git(&["add", "app.txt", "test.txt"]).unwrap();
    repo.write(
        "app.txt",
        &staged.replace("original line 30\n", "unstaged scratch\n"),
    )
    .unwrap();
    repo.write("untracked.txt", "private notes\n").unwrap();
    let snapshot = Arc::new(compose_snapshot(&repo.git, &repo.location).unwrap());
    assert_eq!(
        snapshot
            .units()
            .iter()
            .map(|unit| (unit.path.as_str(), unit.hunk_index))
            .collect::<Vec<_>>(),
        [
            ("app.txt", Some(0)),
            ("app.txt", Some(1)),
            ("test.txt", None)
        ]
    );
    let evidence = snapshot.evidence().unwrap();
    assert!(!evidence.contains("unstaged scratch") && !evidence.contains("private notes"));
    let groups = vec![
        group("Fix the application", vec![2, 3]),
        group("Refactor the application", vec![1]),
    ];
    (repo, ComposePlan { snapshot, groups })
}

fn group(title: &str, unit_ids: Vec<u32>) -> ComposeGroup {
    ComposeGroup {
        title: title.into(),
        body: String::new(),
        unit_ids,
    }
}

fn snapshot_files(repo: &TestRepo) -> (Vec<u8>, String, String) {
    (
        fs::read(repo.location.git_dir.join("index")).unwrap(),
        repo.read("app.txt").unwrap(),
        repo.read("untracked.txt").unwrap(),
    )
}

fn compose(
    repo: &TestRepo,
    plan: ComposePlan,
    options: RunOptions<'_>,
) -> Result<OperationOutcome, ryft_git::GitError> {
    Operation::ComposeCommits(Arc::new(plan)).run(
        &repo.git,
        &repo.location,
        &repo.context(),
        options,
    )
}

#[cfg(unix)]
fn hook(repo: &TestRepo, name: &str, script: &str) {
    use std::os::unix::fs::PermissionsExt as _;
    let hooks = repo.dir.path().join("active-hooks");
    fs::create_dir_all(&hooks).unwrap();
    repo.git(&["config", "core.hooksPath", hooks.to_str().unwrap()])
        .unwrap();
    let path = hooks.join(name);
    fs::write(&path, format!("#!/bin/sh\nset -eu\n{script}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn publishes_to_main_and_linked_worktrees_and_undoes_in_one_step() {
    for linked in [false, true] {
        let (repo, plan) = fixture(linked);
        let remote = repo.bare_remote().unwrap();
        repo.git(&["push", "origin", "HEAD:refs/heads/untouched"])
            .unwrap();
        let head = repo.head().unwrap();
        let original_tree = repo.git(&["write-tree"]).unwrap();
        let files = snapshot_files(&repo);
        #[cfg(unix)]
        hook(
            &repo,
            "commit-msg",
            "test ! -e untracked.txt; ! grep -q 'unstaged scratch' app.txt; printf '\\nActual hook message\\n' >> \"$1\"",
        );
        let operation = Operation::ComposeCommits(Arc::new(plan));
        let undo = prepare_undo(&repo.git, &repo.location, &repo.context(), &operation)
            .unwrap()
            .unwrap();
        let OperationOutcome::Composed(outcome) = operation
            .run(
                &repo.git,
                &repo.location,
                &repo.context(),
                RunOptions::default(),
            )
            .unwrap()
        else {
            panic!("missing result");
        };
        assert_eq!(outcome.warning, None);
        assert_eq!(outcome.commits.len(), 2);
        #[cfg(unix)]
        assert!(
            outcome
                .commits
                .iter()
                .all(|commit| commit.message.contains("Actual hook message"))
        );
        let first = &outcome.commits[0];
        let second = &outcome.commits[1];
        assert_eq!(repo.head().unwrap(), second.oid);
        assert_eq!(
            repo.git(&["rev-parse", "HEAD~2"]).unwrap().trim(),
            head.to_string()
        );
        assert_eq!(
            repo.git(&["rev-parse", "HEAD^"]).unwrap().trim(),
            first.oid.to_string()
        );
        assert_eq!(
            repo.git(&["rev-parse", "HEAD^{tree}"]).unwrap(),
            original_tree
        );
        let partial = repo.git(&["show", "HEAD^:app.txt"]).unwrap();
        assert!(partial.contains("fixed") && !partial.contains("refactored"));
        assert_eq!(
            repo.git(&["show", "HEAD^:test.txt"]).unwrap(),
            "regression case\n"
        );
        assert_eq!(snapshot_files(&repo), files);
        assert_eq!(
            remote
                .git(&["rev-parse", "refs/heads/untouched"])
                .unwrap()
                .trim(),
            head.to_string()
        );
        let reflog = repo
            .git(&[
                "reflog",
                "show",
                "--format=%gs",
                "-1",
                if linked { "feature" } else { "main" },
            ])
            .unwrap();
        assert_eq!(reflog.trim(), "Ryft: compose commits");
        let head_reflog = repo
            .git(&["reflog", "show", "--format=%H %gs", "-1", "HEAD"])
            .unwrap();
        assert_eq!(
            head_reflog.trim(),
            format!("{} Ryft: compose commits", second.oid)
        );
        assert!(
            !repo
                .git(&["worktree", "list", "--porcelain"])
                .unwrap()
                .contains("ryft-compose-")
        );
        let undo = undo.finish(&repo.location).unwrap().unwrap();
        Operation::Undo(undo)
            .run(
                &repo.git,
                &repo.location,
                &repo.context(),
                RunOptions::default(),
            )
            .unwrap();
        assert_eq!(repo.head().unwrap(), head);
        assert_eq!(
            repo.git(&["diff", "--cached", "--name-only"]).unwrap(),
            "app.txt\ntest.txt\n"
        );
    }
}

#[test]
fn branch_conditional_settings_apply_in_the_scratch_worktree() {
    for linked in [false, true] {
        let (repo, plan) = fixture(linked);
        let branch = if linked { "feature" } else { "main" };
        let include = repo.dir.path().join("on-branch.gitconfig");
        fs::write(&include, "[user]\n\temail = on-branch@example.test\n").unwrap();
        repo.git(&[
            "config",
            &format!("includeIf.onbranch:{branch}.path"),
            include.to_str().unwrap(),
        ])
        .unwrap();
        compose(&repo, plan, RunOptions::default()).unwrap();
        assert_eq!(
            repo.git(&["log", "-2", "--format=%ae %ce"]).unwrap(),
            "on-branch@example.test on-branch@example.test\n".repeat(2)
        );
    }
}

#[cfg(unix)]
#[test]
fn per_worktree_configuration_applies_in_the_scratch_worktree() {
    use std::os::unix::fs::PermissionsExt as _;
    for linked in [false, true] {
        let (repo, plan) = fixture(linked);
        let hooks = repo.dir.path().join("worktree-hooks");
        fs::create_dir_all(&hooks).unwrap();
        let hook = hooks.join("commit-msg");
        fs::write(
            &hook,
            "#!/bin/sh\nprintf '\\nPer-worktree hook\\n' >> \"$1\"\n",
        )
        .unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o700)).unwrap();
        repo.git(&["config", "extensions.worktreeConfig", "true"])
            .unwrap();
        repo.git(&[
            "config",
            "--worktree",
            "core.hooksPath",
            hooks.to_str().unwrap(),
        ])
        .unwrap();
        let snapshot = Arc::new(compose_snapshot(&repo.git, &repo.location).unwrap());
        let plan = ComposePlan {
            snapshot,
            groups: plan.groups,
        };
        let OperationOutcome::Composed(outcome) =
            compose(&repo, plan, RunOptions::default()).unwrap()
        else {
            panic!("missing result");
        };
        assert_eq!(outcome.commits.len(), 2);
        assert!(
            outcome
                .commits
                .iter()
                .all(|commit| commit.message.contains("Per-worktree hook"))
        );
    }
}

#[test]
fn rejects_invalid_partitions_and_preserves_external_locks() {
    let (repo, plan) = fixture(false);
    for ids in [vec![1, 2, 3], vec![3], vec![3, 65]] {
        let mut invalid = plan.clone();
        invalid.groups[0].unit_ids = ids;
        assert!(compose(&repo, invalid, RunOptions::default()).is_err());
    }
    let head = repo.head().unwrap();
    let files = snapshot_files(&repo);
    let index_lock = repo.location.git_dir.join("index.lock");
    fs::write(&index_lock, "external lock").unwrap();
    assert!(
        compose(&repo, plan.clone(), RunOptions::default())
            .unwrap_err()
            .to_string()
            .contains("Compose again")
    );
    assert_eq!(fs::read_to_string(index_lock).unwrap(), "external lock");
    assert!(
        compose(
            &repo,
            plan,
            RunOptions {
                cancel: Some(Arc::new(AtomicBool::new(true))),
                ..RunOptions::default()
            }
        )
        .is_err()
    );
    assert_eq!(repo.head().unwrap(), head);
    assert_eq!(snapshot_files(&repo), files);
}

#[cfg(unix)]
#[test]
fn hook_failure_staged_changes_and_signing_fail_before_publication() {
    for script in [
        "! grep -q 'Refactor' \"$1\"",
        "printf 'extra\\n' > extra.txt; git add extra.txt",
        "exit 0",
    ] {
        let (repo, plan) = fixture(false);
        let head = repo.head().unwrap();
        let files = snapshot_files(&repo);
        hook(&repo, "commit-msg", script);
        if script == "exit 0" {
            repo.git(&["config", "commit.gpgsign", "true"]).unwrap();
            repo.git(&[
                "config",
                "gpg.program",
                "ryft-test-nonexistent-signing-program",
            ])
            .unwrap();
        }
        assert!(compose(&repo, plan, RunOptions::default()).is_err());
        assert_eq!(repo.head().unwrap(), head);
        assert_eq!(snapshot_files(&repo), files);
        assert!(
            !repo
                .git(&["worktree", "list", "--porcelain"])
                .unwrap()
                .contains("ryft-compose-")
        );
    }
}

#[cfg(unix)]
#[test]
fn stale_index_tip_or_same_tip_branch_switch_cannot_publish() {
    for mutation in [
        "git symbolic-ref HEAD refs/heads/other",
        "git update-ref refs/heads/main refs/heads/other~0",
        "printf 'external staged edit\\n' > external.txt; git add external.txt",
    ] {
        let (repo, plan) = fixture(false);
        let start = repo.head().unwrap();
        let index = snapshot_files(&repo).0;
        repo.git(&["branch", "other"]).unwrap();
        let different = mutation.contains("update-ref");
        if different {
            let new = repo
                .git(&[
                    "commit-tree",
                    "HEAD^{tree}",
                    "-p",
                    "HEAD",
                    "-m",
                    "External commit",
                ])
                .unwrap();
            repo.git(&["update-ref", "refs/heads/other", new.trim()])
                .unwrap();
        }
        let source = repo.workdir().to_str().unwrap();
        let script = format!(
            "if grep -q 'Refactor' \"$1\"; then (unset GIT_DIR GIT_COMMON_DIR GIT_WORK_TREE GIT_INDEX_FILE; cd '{source}'; {mutation}); fi"
        );
        hook(&repo, "commit-msg", &script);
        assert!(
            compose(&repo, plan, RunOptions::default())
                .unwrap_err()
                .to_string()
                .contains("Compose again")
        );
        let branch_tip = repo.git(&["rev-parse", "refs/heads/main"]).unwrap();
        if different {
            assert_eq!(
                branch_tip,
                repo.git(&["rev-parse", "refs/heads/other"]).unwrap()
            );
        } else {
            assert_eq!(branch_tip.trim(), start.to_string());
        }
        if mutation.contains("symbolic-ref") {
            assert_eq!(
                repo.git(&["symbolic-ref", "HEAD"]).unwrap().trim(),
                "refs/heads/other"
            );
            assert_eq!(snapshot_files(&repo).0, index);
        } else if mutation.contains("git add") {
            assert_eq!(
                repo.git(&["show", ":external.txt"]).unwrap().trim(),
                "external staged edit"
            );
        }
    }
}

fn lfs_pointer(object: u64, size: u64) -> String {
    format!("version https://git-lfs.github.com/spec/v1\noid sha256:{object:064x}\nsize {size}\n")
}

#[cfg(unix)]
#[test]
fn composes_lfs_files_as_whole_units_without_smudging() {
    let repo = TestRepo::new().unwrap();
    let source = (0..32)
        .map(|line| format!("original line {line}\n"))
        .collect::<String>();
    repo.write(
        ".gitattributes",
        "*.bin filter=lfs diff=lfs merge=lfs -text\n",
    )
    .unwrap();
    repo.write("app.txt", &source).unwrap();
    repo.write("kept.bin", &lfs_pointer(1, 10)).unwrap();
    repo.write("changed.bin", &lfs_pointer(2, 100)).unwrap();
    repo.write("deleted.bin", &lfs_pointer(3, 7)).unwrap();
    repo.commit_all("Initial").unwrap();
    // A stand-in for `git lfs smudge` that leaves a trace whenever it runs.
    let marker = repo.home().join("smudged");
    repo.git(&[
        "config",
        "filter.lfs.smudge",
        &format!("sh -c 'touch {}; cat'", marker.display()),
    ])
    .unwrap();
    repo.git(&["config", "filter.lfs.clean", "cat"]).unwrap();
    repo.git(&["config", "filter.lfs.required", "true"])
        .unwrap();
    repo.write(
        "app.txt",
        &source
            .replace("original line 2\n", "refactored\n")
            .replace("original line 20\n", "fixed\n"),
    )
    .unwrap();
    repo.write("changed.bin", &lfs_pointer(4, 250)).unwrap();
    repo.write("added.bin", &lfs_pointer(5, 42)).unwrap();
    repo.git(&["rm", "-q", "deleted.bin"]).unwrap();
    repo.git(&["add", "app.txt", "changed.bin", "added.bin"])
        .unwrap();
    let staged_tree = repo.git(&["write-tree"]).unwrap();

    let snapshot = Arc::new(compose_snapshot(&repo.git, &repo.location).unwrap());
    assert_eq!(
        snapshot
            .units()
            .iter()
            .map(|unit| (unit.path.as_str(), unit.hunk_index))
            .collect::<Vec<_>>(),
        [
            ("added.bin", None),
            ("app.txt", Some(0)),
            ("app.txt", Some(1)),
            ("changed.bin", None),
            ("deleted.bin", None),
        ]
    );
    let evidence = snapshot.evidence().unwrap();
    for line in [
        "Git LFS file \"added.bin\": added, 42 bytes\n",
        "Git LFS file \"changed.bin\": changed, 100 → 250 bytes\n",
        "Git LFS file \"deleted.bin\": deleted, was 7 bytes\n",
    ] {
        assert!(evidence.contains(line), "{line:?} missing from {evidence}");
    }
    assert!(!evidence.contains("oid sha256:") && !evidence.contains("git-lfs.github.com"));
    assert_eq!(
        snapshot.unit_patch(4).unwrap(),
        "Git LFS file \"changed.bin\": changed, 100 → 250 bytes\n"
    );

    let plan = ComposePlan {
        snapshot,
        groups: vec![
            group("Update assets", vec![1, 4, 5]),
            group("Refactor the application", vec![2, 3]),
        ],
    };
    let OperationOutcome::Composed(outcome) = compose(&repo, plan, RunOptions::default()).unwrap()
    else {
        panic!("missing result");
    };
    assert_eq!(outcome.commits.len(), 2);
    assert_eq!(
        repo.git(&["rev-parse", "HEAD^{tree}"]).unwrap(),
        staged_tree
    );
    assert_eq!(
        repo.git(&["show", "HEAD~1:changed.bin"]).unwrap(),
        lfs_pointer(4, 250)
    );
    assert_eq!(
        repo.git(&["show", "HEAD~1:added.bin"]).unwrap(),
        lfs_pointer(5, 42)
    );
    assert!(repo.git(&["cat-file", "-e", "HEAD~1:deleted.bin"]).is_err());
    assert_eq!(repo.git(&["show", "HEAD~1:app.txt"]).unwrap(), source);
    assert!(
        !marker.exists(),
        "the scratch checkout ran the LFS smudge filter"
    );
}

#[test]
fn blocks_lfs_files_not_stored_as_pointers() {
    for (committed, staged) in [
        (None, "plain content\n".to_owned()),
        (Some("plain content\n"), lfs_pointer(6, 14)),
    ] {
        let repo = TestRepo::new().unwrap();
        repo.write("app.txt", "one\n").unwrap();
        if let Some(committed) = committed {
            repo.write("data.bin", committed).unwrap();
        }
        repo.commit_all("Initial").unwrap();
        repo.write(".gitattributes", "*.bin filter=lfs -text\n")
            .unwrap();
        repo.write("data.bin", &staged).unwrap();
        repo.write("app.txt", "two\n").unwrap();
        repo.git(&["add", ".gitattributes", "data.bin", "app.txt"])
            .unwrap();
        let error = compose_snapshot(&repo.git, &repo.location)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains(
                "Compose Commits cannot include data.bin: it is marked for Git LFS but isn't stored as an LFS pointer."
            ),
            "{error}"
        );
    }
}
