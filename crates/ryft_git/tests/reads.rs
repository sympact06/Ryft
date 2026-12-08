use std::{sync::atomic::AtomicBool, time::Instant};

use ryft_git::{
    ChangeKind, CompareMode, EditRefusal, FilePatch, GitError, HeadState, ImageKind, Oid,
    PatchOptions, PatchScope, RefKind, SequenceState, SubmoduleInfo, SubmoduleState, blame_file,
    commit_file_patch, compare_file_patch, file_history, is_lfs_path, load_commit_details,
    load_commit_summaries, load_commits_range, load_compare, load_edit_range, load_snapshot,
    load_status, load_topology, search_commits, staged_file_patch,
    test_support::{TestRepo, file_url},
    unstaged_file_patch, uses_lfs,
};

#[test]
fn detected_git_reports_its_version_number() {
    let repo = TestRepo::new().unwrap();
    let version = repo.git.version();
    assert!(
        version.starts_with(|first: char| first.is_ascii_digit()),
        "unexpected version {version:?}"
    );
}

#[test]
fn image_files_produce_image_patches() {
    let repo = TestRepo::new().unwrap();
    let first = b"\x89PNG\r\n\x1a\n\0one".to_vec();
    let second = b"\x89PNG\r\n\x1a\n\0two".to_vec();
    std::fs::write(repo.workdir().join("img.png"), &first).unwrap();
    repo.commit_all("Add image").unwrap();
    std::fs::write(repo.workdir().join("img.png"), &second).unwrap();

    let expected = FilePatch::Image {
        kind: ImageKind::Png,
        old: Some(first.clone()),
        new: Some(second.clone()),
    };
    let options = PatchOptions::default();
    assert_eq!(
        unstaged_file_patch(repo.workdir(), "img.png", &PatchScope::File, options).unwrap(),
        expected
    );
    repo.git(&["add", "img.png"]).unwrap();
    assert_eq!(
        staged_file_patch(repo.workdir(), "img.png", &PatchScope::File, options).unwrap(),
        expected
    );

    repo.commit_all("Change image").unwrap();
    std::fs::remove_file(repo.workdir().join("img.png")).unwrap();
    assert_eq!(
        unstaged_file_patch(repo.workdir(), "img.png", &PatchScope::File, options).unwrap(),
        FilePatch::Image {
            kind: ImageKind::Png,
            old: Some(second),
            new: None,
        }
    );
}

#[test]
fn whitespace_only_changes_disappear_when_ignored() {
    let repo = TestRepo::new().unwrap();
    repo.write("a.txt", "a\nb\n").unwrap();
    repo.commit_all("Add a").unwrap();
    repo.write("a.txt", "a  \nb\n").unwrap();

    let text = |ignore_whitespace| {
        let options = PatchOptions {
            force: false,
            ignore_whitespace,
        };
        match unstaged_file_patch(repo.workdir(), "a.txt", &PatchScope::File, options).unwrap() {
            FilePatch::Text(bytes) => String::from_utf8(bytes).unwrap(),
            other => panic!("unexpected patch {other:?}"),
        }
    };
    assert!(text(true).trim().is_empty(), "{}", text(true));
    assert!(!text(false).trim().is_empty());
}

#[test]
fn file_history_and_blame_follow_the_commits_that_touched_a_file() {
    let repo = TestRepo::new().unwrap();
    repo.write("a.txt", "one\ntwo\n").unwrap();
    let first = repo.commit_all("Add a").unwrap();
    repo.write("b.txt", "other\n").unwrap();
    repo.commit_all("Add b").unwrap();
    repo.write("a.txt", "one\nTWO\nthree\n").unwrap();
    let third = repo.commit_all("Change a").unwrap();

    let history = file_history(repo.workdir(), "a.txt", 100).unwrap();
    let subjects: Vec<_> = history
        .iter()
        .map(|entry| entry.commit.summary.as_str())
        .collect();
    assert_eq!(subjects, ["Change a", "Add a"]);
    assert_eq!(file_history(repo.workdir(), "a.txt", 1).unwrap().len(), 1);
    assert!(
        file_history(repo.workdir(), "missing.txt", 100)
            .unwrap()
            .is_empty()
    );

    let blame = blame_file(repo.workdir(), "a.txt").unwrap();
    let owners: Vec<_> = blame
        .iter()
        .map(|line| (line.text.as_str(), line.oid, line.starts_block))
        .collect();
    assert_eq!(
        owners,
        [
            ("one", first, true),
            ("TWO", third, true),
            ("three", third, false),
        ]
    );
    assert_eq!(blame[1].summary, "Change a");
    assert_eq!(blame[1].author_name, "Ryft Test");
}

#[test]
fn file_history_follows_renames() {
    let repo = TestRepo::new().unwrap();
    let body: String = (1..=20).map(|ix| format!("line {ix}\n")).collect();
    repo.write("a.txt", &body).unwrap();
    let c1 = repo.commit_all("Add a").unwrap();
    repo.write("a.txt", &format!("{body}line 21\n")).unwrap();
    let c2 = repo.commit_all("Change a").unwrap();
    repo.git(&["mv", "a.txt", "b.txt"]).unwrap();
    let c3 = repo.commit_all("Rename a to b").unwrap();
    repo.write("b.txt", &format!("{body}line 21\nline 22\n"))
        .unwrap();
    let c4 = repo.commit_all("Change b").unwrap();

    let history = file_history(repo.workdir(), "b.txt", 100).unwrap();
    let entries: Vec<_> = history
        .iter()
        .map(|entry| (entry.commit.oid, entry.path.as_str()))
        .collect();
    assert_eq!(
        entries,
        [(c4, "b.txt"), (c3, "b.txt"), (c2, "a.txt"), (c1, "a.txt")]
    );
}

#[test]
fn blame_marks_uncommitted_lines() {
    let repo = TestRepo::new().unwrap();
    repo.write("a.txt", "one\ntwo\n").unwrap();
    let first = repo.commit_all("Add a").unwrap();
    repo.write("a.txt", "one\nTWO\nthree\n").unwrap();

    let zero = ryft_git::Oid::ZERO_SHA1;
    let owners = |path: &str| -> Vec<(String, ryft_git::Oid)> {
        blame_file(repo.workdir(), path)
            .unwrap()
            .into_iter()
            .map(|line| (line.text, line.oid))
            .collect()
    };
    assert_eq!(
        owners("a.txt"),
        [
            ("one".to_string(), first),
            ("TWO".to_string(), zero),
            ("three".to_string(), zero),
        ]
    );
    let uncommitted = blame_file(repo.workdir(), "a.txt").unwrap();
    assert!(uncommitted[1].starts_block && !uncommitted[2].starts_block);
    assert_eq!(uncommitted[1].author_name, "");

    repo.write("new.txt", "fresh\nlines\n").unwrap();
    assert_eq!(
        owners("new.txt"),
        [("fresh".to_string(), zero), ("lines".to_string(), zero)]
    );

    std::fs::remove_file(repo.workdir().join("a.txt")).unwrap();
    assert_eq!(
        owners("a.txt"),
        [("one".to_string(), first), ("two".to_string(), first)]
    );
    assert!(blame_file(repo.workdir(), "missing.txt").is_err());
}

#[test]
fn compare_lists_changes_between_two_commits() {
    let repo = TestRepo::new().unwrap();
    repo.write("x.txt", "one\n").unwrap();
    let c1 = repo.commit_all("Add x").unwrap();
    repo.write("y.txt", "why\n").unwrap();
    repo.write("x.txt", "one\ntwo\n").unwrap();
    let c2 = repo.commit_all("Add y, change x").unwrap();

    let compare = load_compare(repo.workdir(), c1, c2, CompareMode::Direct).unwrap();
    assert_eq!((compare.base.oid, compare.target.oid), (c1, c2));
    assert_eq!(compare.from().oid, c1);
    let files: Vec<_> = compare
        .files
        .iter()
        .map(|file| (file.path.as_str(), file.kind))
        .collect();
    assert_eq!(
        files,
        [
            ("x.txt", ChangeKind::Modified),
            ("y.txt", ChangeKind::Added)
        ]
    );
    let FilePatch::Text(patch) = compare_file_patch(
        repo.workdir(),
        c1,
        c2,
        "x.txt",
        &PatchScope::File,
        PatchOptions::default(),
    )
    .unwrap() else {
        panic!("expected a text patch");
    };
    let patch = String::from_utf8(patch).unwrap();
    assert!(patch.contains("+two"), "{patch}");
}

fn compared_paths(repo: &TestRepo, base: Oid, target: Oid, mode: CompareMode) -> Vec<String> {
    load_compare(repo.workdir(), base, target, mode)
        .unwrap()
        .files
        .into_iter()
        .map(|file| file.path)
        .collect()
}

#[test]
fn git_workflow_compare_from_the_merge_base_lists_only_one_side() {
    let repo = TestRepo::new().unwrap();
    repo.write("shared.txt", "shared\n").unwrap();
    let fork = repo.commit_all("Shared").unwrap();
    repo.git(&["branch", "topic"]).unwrap();
    repo.git(&["branch", "behind"]).unwrap();
    repo.write("base-only.txt", "base line\n").unwrap();
    let main = repo.commit_all("Main work").unwrap();
    repo.git(&["switch", "-q", "topic"]).unwrap();
    repo.write("topic-only.txt", "topic line\n").unwrap();
    let topic = repo.commit_all("Topic work").unwrap();

    assert_eq!(
        compared_paths(&repo, main, topic, CompareMode::Direct),
        ["base-only.txt", "topic-only.txt"]
    );
    let details = load_compare(repo.workdir(), main, topic, CompareMode::MergeBase).unwrap();
    assert_eq!((details.base.oid, details.target.oid), (main, topic));
    assert_eq!(
        details.merge_base.as_ref().map(|commit| commit.oid),
        Some(fork)
    );
    assert_eq!(details.from().oid, fork);
    assert_eq!(
        compared_paths(&repo, main, topic, CompareMode::MergeBase),
        ["topic-only.txt"]
    );
    let FilePatch::Text(patch) = compare_file_patch(
        repo.workdir(),
        details.from().oid,
        topic,
        "topic-only.txt",
        &PatchScope::File,
        PatchOptions::default(),
    )
    .unwrap() else {
        panic!("expected a text patch");
    };
    assert!(String::from_utf8(patch).unwrap().contains("+topic line"));
    assert_eq!(
        compared_paths(&repo, topic, main, CompareMode::MergeBase),
        ["base-only.txt"]
    );
    // A branch that adds nothing shows nothing, not the base's changes.
    let behind = repo.git(&["rev-parse", "behind"]).unwrap();
    let behind = ryft_git::parse_oid(behind.trim()).unwrap();
    assert!(compared_paths(&repo, main, behind, CompareMode::MergeBase).is_empty());

    repo.git(&["switch", "-q", "--orphan", "unrelated"])
        .unwrap();
    repo.write("other.txt", "other root\n").unwrap();
    let unrelated = repo.commit_all("Unrelated root").unwrap();
    match load_compare(repo.workdir(), main, unrelated, CompareMode::MergeBase) {
        Err(GitError::Invalid(message)) => {
            assert_eq!(message, "No common ancestor found in this repository.")
        }
        other => panic!("expected no common ancestor, got {other:?}"),
    }
}

#[test]
fn commit_edits_refuse_commits_they_cannot_rewrite() {
    let repo = TestRepo::new().unwrap();
    repo.write("a.txt", "one\n").unwrap();
    let root = repo.commit_all("Root").unwrap();
    repo.write("a.txt", "two\n").unwrap();
    let second = repo.commit_all("Second").unwrap();
    repo.git(&["checkout", "-q", "-b", "side"]).unwrap();
    repo.write("side.txt", "side\n").unwrap();
    let side = repo.commit_all("Side").unwrap();
    repo.git(&["checkout", "-q", "-"]).unwrap();
    repo.write("main.txt", "main\n").unwrap();
    let main = repo.commit_all("Main").unwrap();
    repo.git(&["merge", "-q", "--no-ff", "-m", "Merge side", "side"])
        .unwrap();
    let merge = repo.head().unwrap();

    let refusal = |target, fold| load_edit_range(repo.workdir(), target, fold).unwrap().err();
    assert_eq!(refusal(root, false), Some(EditRefusal::RootCommit));
    assert_eq!(refusal(second, true), Some(EditRefusal::ParentIsRoot));
    assert_eq!(refusal(merge, false), Some(EditRefusal::MergeCommit));
    assert_eq!(refusal(main, false), Some(EditRefusal::MergeInRange));

    repo.git(&["reset", "-q", "--hard", "HEAD~1"]).unwrap();
    assert_eq!(refusal(side, false), Some(EditRefusal::NotOnCurrentBranch));
    let range = load_edit_range(repo.workdir(), main, false)
        .unwrap()
        .unwrap();
    assert_eq!(range.base, second);
    assert_eq!(range.commits.len(), 1);

    let commits =
        |targets: &[Oid], older| load_commits_range(repo.workdir(), targets, older).unwrap();
    assert_eq!(
        commits(&[main, root], 0).err(),
        Some(EditRefusal::RootCommit)
    );
    // Every target is checked, not only the oldest.
    assert_eq!(
        commits(&[main, merge], 0).err(),
        Some(EditRefusal::MergeCommit)
    );
    assert_eq!(
        commits(&[main, side], 0).err(),
        Some(EditRefusal::NotOnCurrentBranch)
    );
    assert_eq!(
        commits(&[side], 0).err(),
        Some(EditRefusal::NotOnCurrentBranch)
    );
    // Older commits stop at the root, which a rebase can't take as its base.
    let range = commits(&[main], 5).unwrap();
    assert_eq!(range.base, root);
    assert_eq!(range.commits.len(), 2);
}

#[test]
fn linear_history_topology_and_summaries() {
    let repo = TestRepo::new().unwrap();
    let mut oids = Vec::new();
    for ix in 1..=3 {
        repo.write("notes.txt", &format!("line {ix}\n")).unwrap();
        oids.push(repo.commit_all(&format!("Add line {ix}")).unwrap());
    }
    let topology = load_topology(repo.workdir(), true).unwrap();
    assert_eq!(topology.oids, vec![oids[2], oids[1], oids[0]]);
    assert_eq!(topology.parents[0].as_slice(), &[1]);
    assert_eq!(topology.parents[1].as_slice(), &[2]);
    assert!(topology.parents[2].is_empty());
    assert_eq!(topology.row_by_oid[&oids[0]], 2);

    let summaries = load_commit_summaries(repo.workdir(), &topology.oids).unwrap();
    assert_eq!(summaries[0].summary, "Add line 3");
    assert_eq!(summaries[0].author_name, "Ryft Test");
    assert_eq!(summaries[0].author_email, "test@ryft.dev");
    assert!(summaries[0].author_time > summaries[2].author_time);

    let snapshot = load_snapshot(repo.workdir()).unwrap();
    match &snapshot.head {
        HeadState::Branch {
            name,
            oid,
            upstream,
        } => {
            assert_eq!(name, "main");
            assert_eq!(*oid, oids[2]);
            assert!(upstream.is_none());
        }
        other => panic!("unexpected head {other:?}"),
    }
    assert_eq!(snapshot.state, SequenceState::Clean);
    assert_eq!(snapshot.local_branches.len(), 1);
    assert!(snapshot.local_branches[0].is_head);
}

#[test]
fn branch_and_merge_commit() {
    let repo = TestRepo::new().unwrap();
    repo.write("a.txt", "a\n").unwrap();
    let base = repo.commit_all("Base").unwrap();
    repo.git(&["switch", "-q", "-c", "feature/login"]).unwrap();
    repo.write("login.rs", "login\n").unwrap();
    let feature = repo.commit_all("Add login").unwrap();
    repo.git(&["switch", "-q", "main"]).unwrap();
    repo.write("README.md", "readme\n").unwrap();
    let readme = repo.commit_all("Add readme").unwrap();
    repo.git(&[
        "merge",
        "-q",
        "--no-ff",
        "feature/login",
        "-m",
        "Merge feature/login",
    ])
    .unwrap();
    let merge = repo.head().unwrap();

    let topology = load_topology(repo.workdir(), true).unwrap();
    assert_eq!(topology.oids[0], merge);
    let merge_parents: Vec<_> = topology.parents[0]
        .iter()
        .map(|row| topology.oids[*row as usize])
        .collect();
    assert_eq!(merge_parents, vec![readme, feature]);
    assert_eq!(*topology.oids.last().unwrap(), base);

    let details = load_commit_details(repo.workdir(), merge).unwrap();
    assert_eq!(details.parents, vec![readme, feature]);
    assert_eq!(details.files.len(), 1);
    assert_eq!(details.files[0].path, "login.rs");

    let snapshot = load_snapshot(repo.workdir()).unwrap();
    let names: Vec<_> = snapshot
        .local_branches
        .iter()
        .map(|branch| branch.name.as_str())
        .collect();
    assert_eq!(names, vec!["feature/login", "main"]);
}

#[test]
fn tags_annotated_and_lightweight_peel_to_commits() {
    let repo = TestRepo::new().unwrap();
    repo.write("a.txt", "a\n").unwrap();
    let first = repo.commit_all("First").unwrap();
    repo.git(&["tag", "light"]).unwrap();
    repo.write("a.txt", "b\n").unwrap();
    let second = repo.commit_all("Second").unwrap();
    repo.git(&["tag", "-a", "v1.0", "-m", "Release"]).unwrap();
    let snapshot = load_snapshot(repo.workdir()).unwrap();
    let tags: Vec<_> = snapshot
        .tags
        .iter()
        .map(|tag| (tag.name.as_str(), tag.oid))
        .collect();
    assert_eq!(tags, vec![("light", first), ("v1.0", second)]);
    let labels = &snapshot.labels_by_oid[&second];
    assert!(
        labels
            .iter()
            .any(|label| label.kind == RefKind::Tag && label.name == "v1.0")
    );
    assert!(
        labels.iter().any(|label| label.kind == RefKind::LocalBranch
            && label.name == "main"
            && label.is_head)
    );
}

#[test]
fn detached_head() {
    let repo = TestRepo::new().unwrap();
    repo.write("a.txt", "a\n").unwrap();
    let first = repo.commit_all("First").unwrap();
    repo.write("a.txt", "b\n").unwrap();
    repo.commit_all("Second").unwrap();
    repo.git(&["switch", "-q", "--detach", &first.to_string()])
        .unwrap();
    let snapshot = load_snapshot(repo.workdir()).unwrap();
    assert_eq!(snapshot.head, HeadState::Detached { oid: first });
    assert!(
        snapshot.labels_by_oid[&first]
            .iter()
            .any(|label| { label.kind == RefKind::DetachedHead && label.name == "HEAD" })
    );
    assert!(snapshot.local_branches.iter().all(|branch| !branch.is_head));
    let topology = load_topology(repo.workdir(), true).unwrap();
    assert_eq!(topology.oids.len(), 2);
}

#[test]
fn unborn_repository() {
    let repo = TestRepo::new().unwrap();
    let topology = load_topology(repo.workdir(), true).unwrap();
    assert!(topology.oids.is_empty());
    let snapshot = load_snapshot(repo.workdir()).unwrap();
    assert_eq!(
        snapshot.head,
        HeadState::Unborn {
            name: "main".to_string()
        }
    );
    assert!(snapshot.local_branches.is_empty());
}

#[test]
fn remote_branches_and_upstream_tracking() {
    let repo = TestRepo::new().unwrap();
    repo.write("a.txt", "a\n").unwrap();
    let first = repo.commit_all("First").unwrap();
    let remote = repo.bare_remote().unwrap();
    repo.git(&["push", "-q", "-u", "origin", "main"]).unwrap();
    repo.git(&["fetch", "-q", "origin"]).unwrap();
    repo.write("a.txt", "b\n").unwrap();
    let second = repo.commit_all("Second").unwrap();

    let snapshot = load_snapshot(repo.workdir()).unwrap();
    assert_eq!(snapshot.remotes.len(), 1);
    assert_eq!(snapshot.remotes[0].name, "origin");
    assert_eq!(snapshot.remotes[0].url, remote.remote_url());
    assert_eq!(snapshot.remote_branches.len(), 1);
    assert_eq!(snapshot.remote_branches[0].remote, "origin");
    assert_eq!(snapshot.remote_branches[0].name, "main");
    assert_eq!(snapshot.remote_branches[0].oid, first);
    let upstream = snapshot.head_upstream().unwrap();
    assert_eq!(upstream.remote, "origin");
    assert_eq!(upstream.branch, "main");
    assert_eq!((upstream.ahead, upstream.behind), (1, 0));
    assert!(!snapshot.head_is_published);
    assert!(
        snapshot.labels_by_oid[&first]
            .iter()
            .any(|label| { label.kind == RefKind::RemoteBranch && label.name == "origin/main" })
    );
    assert_eq!(snapshot.head_oid(), Some(second));

    let without_remotes = load_topology(repo.workdir(), false).unwrap();
    assert_eq!(without_remotes.oids.len(), 2);

    repo.git(&["push", "-q"]).unwrap();
    let snapshot = load_snapshot(repo.workdir()).unwrap();
    assert!(snapshot.head_is_published);
}

#[test]
fn default_branch_follows_the_remote_head() {
    let repo = TestRepo::new().unwrap();
    repo.write("a.txt", "a\n").unwrap();
    repo.commit_all("First").unwrap();
    repo.git(&["branch", "develop"]).unwrap();
    repo.git(&["branch", "master"]).unwrap();
    let snapshot = load_snapshot(repo.workdir()).unwrap();
    assert_eq!(snapshot.default_branch.as_deref(), Some("main"));

    repo.git(&["branch", "-q", "-m", "main", "trunk"]).unwrap();
    let snapshot = load_snapshot(repo.workdir()).unwrap();
    assert_eq!(snapshot.default_branch.as_deref(), Some("master"));

    let _remote = repo.bare_remote().unwrap();
    repo.git(&["push", "-q", "origin", "develop"]).unwrap();
    repo.git(&["remote", "set-head", "origin", "develop"])
        .unwrap();
    let snapshot = load_snapshot(repo.workdir()).unwrap();
    assert_eq!(snapshot.default_branch.as_deref(), Some("develop"));
}

#[test]
fn stash_list_is_newest_first() {
    let repo = TestRepo::new().unwrap();
    repo.write("a.txt", "a\n").unwrap();
    repo.commit_all("First").unwrap();
    repo.write("a.txt", "one\n").unwrap();
    repo.git(&["stash", "push", "-q", "-m", "first stash"])
        .unwrap();
    repo.write("a.txt", "two\n").unwrap();
    repo.git(&["stash", "push", "-q", "-m", "second stash"])
        .unwrap();
    let snapshot = load_snapshot(repo.workdir()).unwrap();
    assert_eq!(snapshot.stashes.len(), 2);
    assert_eq!(snapshot.stashes[0].index, 0);
    assert!(snapshot.stashes[0].message.contains("second stash"));
    assert!(snapshot.stashes[1].message.contains("first stash"));
    let stash_details = load_commit_details(repo.workdir(), snapshot.stashes[0].oid).unwrap();
    assert_eq!(stash_details.files[0].path, "a.txt");
}

#[test]
fn rename_detection_in_commit_details() {
    let repo = TestRepo::new().unwrap();
    let content = (0..40).map(|ix| format!("line {ix}\n")).collect::<String>();
    repo.write("old_name.txt", &content).unwrap();
    repo.commit_all("Add file").unwrap();
    repo.git(&["mv", "old_name.txt", "new_name.txt"]).unwrap();
    let renamed = repo.commit_all("Rename file").unwrap();
    let details = load_commit_details(repo.workdir(), renamed).unwrap();
    assert_eq!(details.files.len(), 1);
    let file = &details.files[0];
    assert_eq!(file.kind, ChangeKind::Renamed);
    assert_eq!(file.path, "new_name.txt");
    assert_eq!(file.old_path.as_deref(), Some("old_name.txt"));
    assert_eq!(details.summary, "Rename file");
}

fn patch_text(patch: FilePatch) -> String {
    match patch {
        FilePatch::Text(bytes) => String::from_utf8(bytes).unwrap(),
        other => panic!("expected a text patch, got {other:?}"),
    }
}

#[test]
fn file_scoped_patches_match_whole_tree_patches() {
    let repo = TestRepo::new().unwrap();
    let body = |name: &str| {
        (0..40)
            .map(|ix| format!("{name} {ix}\n"))
            .collect::<String>()
    };
    for ix in 0..50 {
        repo.write(&format!("dir{}/f{ix}.txt", ix % 5), &body("old"))
            .unwrap();
    }
    repo.write("old_name.txt", &body("moved")).unwrap();
    repo.write("gone.txt", &body("gone")).unwrap();
    repo.commit_all("Base").unwrap();
    for ix in 0..50 {
        repo.write(
            &format!("dir{}/f{ix}.txt", ix % 5),
            &body(&format!("new {ix}")),
        )
        .unwrap();
    }
    repo.git(&["mv", "old_name.txt", "new_name.txt"]).unwrap();
    std::fs::remove_file(repo.workdir().join("gone.txt")).unwrap();
    repo.write("untracked/deep/fresh.txt", "fresh\n").unwrap();
    let workdir = repo.workdir();
    let options = PatchOptions::default();

    for path in ["dir3/f8.txt", "gone.txt", "untracked/deep/fresh.txt"] {
        let scoped =
            patch_text(unstaged_file_patch(workdir, path, &PatchScope::File, options).unwrap());
        let whole =
            patch_text(unstaged_file_patch(workdir, path, &PatchScope::Tree, options).unwrap());
        assert!(!scoped.is_empty(), "{path}");
        assert_eq!(scoped, whole, "{path}");
    }
    let scoped = patch_text(
        unstaged_file_patch(workdir, "dir3/f8.txt", &PatchScope::File, options).unwrap(),
    );
    assert!(scoped.contains("+new 8 0\n"), "{scoped}");
    assert!(!scoped.contains("f13.txt"), "{scoped}");

    repo.git(&["add", "-A"]).unwrap();
    let staged =
        |scope| patch_text(staged_file_patch(workdir, "dir3/f8.txt", scope, options).unwrap());
    assert_eq!(staged(&PatchScope::File), staged(&PatchScope::Tree));
    let commit = repo.commit_all("Change everything").unwrap();
    for path in ["dir3/f8.txt", "gone.txt", "untracked/deep/fresh.txt"] {
        let scoped = patch_text(
            commit_file_patch(workdir, commit, path, &PatchScope::File, options).unwrap(),
        );
        let whole = patch_text(
            commit_file_patch(workdir, commit, path, &PatchScope::Tree, options).unwrap(),
        );
        assert!(!scoped.is_empty(), "{path}");
        assert_eq!(scoped, whole, "{path}");
    }
}

#[test]
fn renamed_files_stay_renames_in_scoped_patches() {
    let repo = TestRepo::new().unwrap();
    let content = (0..40).map(|ix| format!("line {ix}\n")).collect::<String>();
    repo.write("old_name.txt", &content).unwrap();
    repo.write("other.txt", "other\n").unwrap();
    let base = repo.commit_all("Add files").unwrap();
    let workdir = repo.workdir();
    let options = PatchOptions::default();
    let scope = PatchScope::RenamedFrom("old_name.txt".into());
    let assert_rename = |patch: FilePatch| {
        let text = patch_text(patch);
        assert!(
            text.contains("rename from old_name.txt\nrename to new_name.txt\n"),
            "{text}"
        );
    };

    // An unstaged rename is a deleted tracked file and an untracked one.
    std::fs::rename(workdir.join("old_name.txt"), workdir.join("new_name.txt")).unwrap();
    repo.write("other.txt", "changed\n").unwrap();
    let status = load_status(workdir).unwrap();
    let entry = status
        .unstaged
        .iter()
        .find(|entry| entry.path == "new_name.txt")
        .unwrap();
    assert_eq!(entry.old_path.as_deref(), Some("old_name.txt"));
    assert_rename(unstaged_file_patch(workdir, "new_name.txt", &scope, options).unwrap());

    repo.git(&["add", "-A"]).unwrap();
    assert_rename(staged_file_patch(workdir, "new_name.txt", &scope, options).unwrap());
    let renamed = repo.commit_all("Rename").unwrap();
    assert_rename(commit_file_patch(workdir, renamed, "new_name.txt", &scope, options).unwrap());
    assert_rename(
        compare_file_patch(workdir, base, renamed, "new_name.txt", &scope, options).unwrap(),
    );
    assert_rename(
        commit_file_patch(workdir, renamed, "new_name.txt", &PatchScope::Tree, options).unwrap(),
    );
}

#[test]
fn non_utf8_author_is_decoded_lossily() {
    let repo = TestRepo::new().unwrap();
    let stream = b"commit refs/heads/main\nauthor J\xe9r\xf4me <jerome@example.com> 1700000000 +0100\ncommitter J\xe9r\xf4me <jerome@example.com> 1700000000 +0100\ndata 12\nCaf\xe9 commit\n\n";
    let mut context = repo.context();
    context.env.push((
        "GIT_DIR".to_string(),
        repo.location.git_dir.display().to_string(),
    ));
    repo.git
        .run(
            repo.workdir(),
            &[
                std::ffi::OsStr::new("fast-import"),
                std::ffi::OsStr::new("--quiet"),
            ],
            &context,
            ryft_git::RunOptions {
                stdin: Some(stream.to_vec()),
                ..Default::default()
            },
        )
        .unwrap();
    let topology = load_topology(repo.workdir(), true).unwrap();
    let summaries = load_commit_summaries(repo.workdir(), &topology.oids).unwrap();
    assert_eq!(summaries[0].author_name, "J\u{FFFD}r\u{FFFD}me");
    assert_eq!(summaries[0].summary, "Caf\u{FFFD} commit");
    assert_eq!(summaries[0].author_offset_minutes, 60);
    let details = load_commit_details(repo.workdir(), topology.oids[0]).unwrap();
    assert_eq!(details.author.name, "J\u{FFFD}r\u{FFFD}me");
}

#[test]
fn search_matches_message_author_and_oid_prefix() {
    let repo = TestRepo::new().unwrap();
    repo.write("a.txt", "a\n").unwrap();
    let first = repo.commit_all("Initial import").unwrap();
    repo.write("a.txt", "b\n").unwrap();
    repo.commit_all("Fix login bug").unwrap();
    let topology = load_topology(repo.workdir(), true).unwrap();
    let cancel = AtomicBool::new(false);
    assert_eq!(
        search_commits(repo.workdir(), &topology, "LOGIN", &cancel, 10).unwrap(),
        vec![0]
    );
    assert_eq!(
        search_commits(repo.workdir(), &topology, "ryft.dev", &cancel, 10).unwrap(),
        vec![0, 1]
    );
    let prefix = &first.to_string()[..7];
    assert_eq!(
        search_commits(repo.workdir(), &topology, prefix, &cancel, 10).unwrap(),
        vec![1]
    );
    assert!(
        search_commits(repo.workdir(), &topology, "nothing-matches", &cancel, 10)
            .unwrap()
            .is_empty()
    );
}

#[test]
#[ignore = "generates a 100k-commit repository; run with --release -- --ignored"]
fn large_history_layout_performance() {
    let keep = std::env::var_os("RYFT_KEEP_LARGE_REPO");
    let temporary = tempfile::tempdir().unwrap();
    let directory = keep
        .as_ref()
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| temporary.path().join("large"));
    let start = Instant::now();
    if !directory.join(".git").exists() {
        ryft_git::test_support::generate_large_history(&directory, 100_000).unwrap();
    }
    let generated = start.elapsed();

    let start = Instant::now();
    let topology = load_topology(&directory, true).unwrap();
    let topology_time = start.elapsed();
    assert_eq!(topology.oids.len(), 100_000);

    let start = Instant::now();
    let summaries = load_commit_summaries(&directory, &topology.oids[..2000]).unwrap();
    let summaries_time = start.elapsed();
    assert_eq!(summaries.len(), 2000);

    let start = Instant::now();
    let mut builder = ryft_graph::GraphBuilder::new();
    let mut max_lanes = 0;
    for (row, parents) in topology.parents.iter().enumerate() {
        let graph_row = builder.push(row as u32, parents);
        max_lanes = max_lanes.max(graph_row.lane_count);
    }
    let layout_time = start.elapsed();
    println!(
        "generate {generated:?}, topology {topology_time:?}, 2000 summaries {summaries_time:?}, layout {layout_time:?}, max lanes {max_lanes}"
    );
    assert!(topology_time + summaries_time + layout_time < std::time::Duration::from_secs(20));
}

#[test]
fn submodules_report_their_state_and_hide_unstageable_edits() {
    let library = TestRepo::new().unwrap();
    library.write("lib.txt", "library\n").unwrap();
    let library_head = library.commit_all("Library").unwrap();
    let repo = TestRepo::new().unwrap();
    repo.write("app.txt", "app\n").unwrap();
    repo.commit_all("App").unwrap();
    repo.add_submodule(&library, "sub").unwrap();

    let snapshot = load_snapshot(repo.workdir()).unwrap();
    // `git submodule add` records Windows paths with forward slashes.
    let url = file_url(library.workdir()).replace('\\', "/");
    assert_eq!(
        snapshot.submodules,
        [SubmoduleInfo {
            name: "sub".into(),
            path: "sub".into(),
            url: Some(url),
            head: Some(library_head),
            state: SubmoduleState::UpToDate,
        }]
    );
    assert!(load_status(repo.workdir()).unwrap().is_clean());

    repo.write("sub/lib.txt", "edited\n").unwrap();
    let snapshot = load_snapshot(repo.workdir()).unwrap();
    assert_eq!(snapshot.submodules[0].state, SubmoduleState::Changed);
    let status = load_status(repo.workdir()).unwrap();
    assert!(status.unstaged.iter().all(|entry| entry.path != "sub"));
}

#[test]
fn lfs_files_are_flagged_by_their_attributes() {
    let repo = TestRepo::new().unwrap();
    assert!(!uses_lfs(repo.workdir()));
    repo.write(
        ".gitattributes",
        "*.bin filter=lfs diff=lfs merge=lfs -text\n",
    )
    .unwrap();
    repo.write("a.bin", "binary\n").unwrap();
    repo.write("a.txt", "text\n").unwrap();

    let status = load_status(repo.workdir()).unwrap();
    let lfs: Vec<_> = status
        .unstaged
        .iter()
        .map(|entry| (entry.path.as_str(), entry.lfs))
        .collect();
    assert_eq!(
        lfs,
        [(".gitattributes", false), ("a.bin", true), ("a.txt", false)]
    );
    assert!(is_lfs_path(repo.workdir(), "a.bin"));
    assert!(!is_lfs_path(repo.workdir(), "a.txt"));
    assert!(uses_lfs(repo.workdir()));
}

#[test]
fn patches_of_non_utf8_file_names_are_refused() {
    let repo = TestRepo::new().unwrap();
    // Most file systems here reject such names, so the file only exists in
    // the index.
    let repository = git2::Repository::open(repo.workdir()).unwrap();
    let mut index = repository.index().unwrap();
    let entry = git2::IndexEntry {
        ctime: git2::IndexTime::new(0, 0),
        mtime: git2::IndexTime::new(0, 0),
        dev: 0,
        ino: 0,
        mode: 0o100644,
        uid: 0,
        gid: 0,
        file_size: 0,
        id: git2::Oid::ZERO_SHA1,
        flags: 0,
        flags_extended: 0,
        path: b"caf\xe9.txt".to_vec(),
    };
    index.add_frombuffer(&entry, b"one\n").unwrap();
    index.write().unwrap();

    let status = load_status(repo.workdir()).unwrap();
    let path = &status.staged[0].path;
    assert_eq!(path, "caf\u{fffd}.txt");
    let error = staged_file_patch(
        repo.workdir(),
        path,
        &PatchScope::File,
        PatchOptions::default(),
    )
    .unwrap_err();
    assert!(error.to_string().contains("isn't valid UTF-8"), "{error}");
}

#[test]
fn git_workflow_force_push_preview_lists_what_the_remote_branch_loses() {
    let repo = TestRepo::new().unwrap();
    repo.write("a.txt", "base\n").unwrap();
    let base = repo.commit_all("Base").unwrap();
    let mut published = Vec::new();
    for ix in 0..12 {
        repo.write("a.txt", &format!("published {ix}\n")).unwrap();
        published.push(repo.commit_all(&format!("Published {ix}")).unwrap());
    }
    let upstream = *published.last().unwrap();
    repo.git(&["reset", "-q", "--hard", &base.to_string()])
        .unwrap();
    repo.write("a.txt", "rewritten\n").unwrap();
    let local = repo.commit_all("Rewritten").unwrap();

    let replaced = ryft_git::force_push_preview(repo.workdir(), local, upstream).unwrap();
    assert_eq!(replaced.len(), ryft_git::FORCE_PUSH_PREVIEW_COMMITS + 1);
    let newest_first: Vec<_> = published.iter().rev().take(11).copied().collect();
    assert_eq!(
        replaced.iter().map(|commit| commit.oid).collect::<Vec<_>>(),
        newest_first
    );
    // A local branch that only adds commits needs no force push.
    assert!(
        ryft_git::force_push_preview(repo.workdir(), local, base)
            .unwrap()
            .is_empty()
    );
}

fn reflog_oids(workdir: &std::path::Path) -> Vec<Oid> {
    ryft_git::head_reflog(workdir)
        .unwrap()
        .into_iter()
        .map(|entry| entry.oid)
        .collect()
}

#[test]
fn git_workflow_head_reflog_lists_only_the_opened_worktree() {
    let repo = TestRepo::new().unwrap();
    assert!(ryft_git::head_reflog(repo.workdir()).unwrap().is_empty());

    repo.write("a.txt", "one\n").unwrap();
    let first = repo.commit_all("First").unwrap();
    repo.write("a.txt", "two\n").unwrap();
    let second = repo.commit_all("Second").unwrap();
    let entries = ryft_git::head_reflog(repo.workdir()).unwrap();
    assert_eq!(
        entries
            .iter()
            .map(|entry| (entry.index, entry.oid))
            .collect::<Vec<_>>(),
        [(0, second), (1, first)]
    );
    assert!(
        entries[0].message.contains("Second"),
        "{}",
        entries[0].message
    );

    let linked = repo.dir.path().join("linked");
    let linked_text = linked.display().to_string();
    repo.git(&["worktree", "add", "-q", "-b", "side", &linked_text])
        .unwrap();
    std::fs::write(linked.join("side.txt"), "side\n").unwrap();
    repo.git_in(&linked, &["add", "-A"]).unwrap();
    repo.git_in(&linked, &["commit", "-q", "-m", "Side"])
        .unwrap();
    let side = repo.git_in(&linked, &["rev-parse", "HEAD"]).unwrap();
    let side = ryft_git::parse_oid(side.trim()).unwrap();
    repo.git_in(&linked, &["switch", "-q", "--detach", &first.to_string()])
        .unwrap();

    let other = repo.dir.path().join("other");
    let other_text = other.display().to_string();
    repo.git(&[
        "worktree",
        "add",
        "-q",
        "-b",
        "other",
        &other_text,
        &first.to_string(),
    ])
    .unwrap();
    std::fs::write(other.join("other.txt"), "other\n").unwrap();
    repo.git_in(&other, &["add", "-A"]).unwrap();
    repo.git_in(&other, &["commit", "-q", "-m", "Other"])
        .unwrap();
    let other_commit = repo.git_in(&other, &["rev-parse", "HEAD"]).unwrap();
    let other_commit = ryft_git::parse_oid(other_commit.trim()).unwrap();

    // Each log starts with the worktree's own moves and holds no other's;
    // creating a worktree logs its first checkout once or twice.
    assert_eq!(reflog_oids(repo.workdir()), [second, first]);
    let linked_log = reflog_oids(&linked);
    assert_eq!(linked_log[..2], [first, side]);
    assert!(!linked_log.contains(&other_commit));
    let other_log = reflog_oids(&other);
    assert_eq!(other_log[0], other_commit);
    assert!(other_log[1..].iter().all(|oid| *oid == first));
}
