use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Entity, TestAppContext,
    component::WindowExt as _,
    test::{TestAppContextExt as _, TestWindowExt as _},
};
use ryft_config::{GitHubAccount, SecretKey};
use ryft_git::test_support::TestRepo;
use ryft_github::test_support::{MockServer, Recorded, Reply, reply};
use ryft_telemetry::event::RepositorySource;

use crate::{
    keyed_id,
    repository::Selection,
    workspace::{
        AppServices, Workspace,
        tests::{init_test_app, open_workspace},
    },
};

const TIMEOUT: Duration = Duration::from_secs(30);
const REMOTE_URL: &str = "https://github.com/acme/widgets.git";

fn run_json(head: &str) -> String {
    format!(
        r#"{{"id":101,"name":"CI","display_title":"Add widgets","run_number":7,"event":"push","status":"completed","conclusion":"failure","head_branch":"main","head_sha":"{head}","html_url":"https://github.com/acme/widgets/actions/runs/101","created_at":"2026-11-14T10:00:00Z","updated_at":"2026-11-14T10:05:00Z","run_started_at":"2026-11-14T10:00:00Z","actor":{{"login":"octo"}}}}"#
    )
}

fn pull_json(number: u64, title: &str, branch: &str, head: &str) -> String {
    let repo = r#"{"full_name":"acme/widgets","clone_url":"https://github.com/acme/widgets.git"}"#;
    format!(
        r#"{{"number":{number},"title":"{title}","state":"open","draft":false,"html_url":"https://github.com/acme/widgets/pull/{number}","user":{{"login":"octo"}},"head":{{"ref":"{branch}","sha":"{head}","repo":{repo}}},"base":{{"ref":"main","sha":"{head}","repo":{repo}}},"body":"Makes widgets better.","created_at":"2026-11-14T09:00:00Z","updated_at":"2026-11-14T09:30:00Z","merged_at":null}}"#
    )
}

const REPOSITORY_JSON: &str = r#"{"full_name":"acme/widgets","name":"widgets","owner":{"login":"acme"},"private":false,"description":null,"clone_url":"https://github.com/acme/widgets.git","ssh_url":"git@github.com:acme/widgets.git","html_url":"https://github.com/acme/widgets","default_branch":"main","pushed_at":"2026-11-14T10:00:00Z"}"#;

const JOBS_JSON: &str = r#"{"total_count":1,"jobs":[{"id":202,"name":"test","status":"completed","conclusion":"failure","started_at":"2026-11-14T10:00:10Z","completed_at":"2026-11-14T10:04:00Z","html_url":"https://github.com/acme/widgets/actions/runs/101/job/202","steps":[{"name":"Run cargo test","status":"completed","conclusion":"failure","number":1}]}]}"#;

const LOG_TEXT: &str = "2026-11-14T10:00:11.0000000Z ##[group]Run cargo test\n2026-11-14T10:03:59.0000000Z test result: FAILED\n2026-11-14T10:03:59.1000000Z ##[endgroup]\n2026-11-14T10:04:00.0000000Z ##[error]Process completed with exit code 101.\n";

const PULL_FILES_JSON: &str = r#"[{"filename":"a.txt","status":"modified","additions":1,"deletions":1,"patch":"@@ -1,2 +1,2 @@\n one\n-two\n+TWO"}]"#;

/// Answers the GitHub API calls of a repository whose remote is acme/widgets.
fn repository_api(request: &Recorded, head: &str) -> Reply {
    match (request.method.as_str(), request.path.as_str()) {
        ("GET", "/repos/acme/widgets") => reply(200, REPOSITORY_JSON),
        ("GET", path) if path.starts_with("/repos/acme/widgets/actions/runs?") => reply(
            200,
            &format!(
                r#"{{"total_count":1,"workflow_runs":[{}]}}"#,
                run_json(head)
            ),
        ),
        ("GET", path) if path.starts_with("/repos/acme/widgets/pulls?") => reply(
            200,
            &format!("[{}]", pull_json(7, "Improve widgets", "fix-typo", head)),
        ),
        ("GET", path) if path.starts_with("/repos/acme/widgets/actions/runs/101/jobs") => {
            reply(200, JOBS_JSON)
        }
        ("GET", "/repos/acme/widgets/actions/jobs/202/logs") => reply(200, LOG_TEXT),
        ("POST", "/repos/acme/widgets/actions/runs/101/rerun-failed-jobs") => reply(201, ""),
        ("POST", "/repos/acme/widgets/pulls") => {
            reply(201, &pull_json(8, "Add feature work", "feature", head))
        }
        ("GET", "/repos/acme/widgets/pulls/7") => reply(
            200,
            r#"{"mergeable":true,"mergeable_state":"clean","merged":false}"#,
        ),
        ("GET", "/repos/acme/widgets/pulls/7/reviews?per_page=100") => {
            reply(200, r#"[{"user":{"login":"reviewer"},"state":"APPROVED"}]"#)
        }
        ("PUT", "/repos/acme/widgets/pulls/7/merge") => reply(200, r#"{"merged":true}"#),
        ("GET", path) if path.starts_with("/repos/acme/widgets/pulls/7/files") => {
            reply(200, PULL_FILES_JSON)
        }
        ("POST", "/repos/acme/widgets/pulls/7/reviews") => reply(200, r#"{"id":1}"#),
        ("GET", path) if path.starts_with("/repos/acme/widgets/issues?") => reply(
            200,
            r#"[{"number":12,"title":"Crash on start","html_url":"https://github.com/acme/widgets/issues/12","user":{"login":"octo"},"labels":[{"name":"bug","color":"d73a4a"}],"body":"It crashes.","created_at":"2026-11-14T08:00:00Z","comments":1}]"#,
        ),
        _ => reply(404, r#"{"message":"Not Found"}"#),
    }
}

fn sign_in_as_octo(server: &MockServer, cx: &mut App) {
    cx.global_mut::<AppServices>().github.endpoints = server.endpoints();
    let services = AppServices::global(cx);
    let profile_id = services.active_profile().id.clone();
    services
        .secrets
        .set(
            &SecretKey {
                profile_id,
                host: "github.com".into(),
                username: "octo".into(),
            },
            "test-token",
        )
        .unwrap();
    AppServices::update_profiles(cx, |profiles, _| {
        for profile in &mut profiles.profiles {
            profile.github = Some(GitHubAccount {
                login: "octo".into(),
                user_id: 1,
                name: None,
                avatar_url: String::new(),
                token_source: ryft_config::TokenSource::Keychain,
            });
        }
    });
}

fn github_entity(
    workspace: &Entity<Workspace>,
    cx: &mut TestAppContext,
) -> Entity<crate::github::GitHubRepository> {
    cx.update(|cx| workspace.read(cx).github().cloned().unwrap())
}

pub(crate) fn requested(server: &MockServer, method: &str, path: &str) -> Option<Recorded> {
    server
        .requests()
        .into_iter()
        .find(|request| request.method == method && request.path == path)
}

pub(crate) async fn click_when_present(
    handle: AnyWindowHandle,
    id: gpui_kit::ElementId,
    cx: &mut TestAppContext,
) {
    let wait_id = id.clone();
    cx.wait_for(handle, TIMEOUT, move |window, _| {
        window.try_find(wait_id.clone()).is_some()
    })
    .await;
    cx.update_window(handle, |_, window, cx| window.click(id, cx))
        .unwrap();
}

#[gpui_kit::test]
async fn a_rejected_sign_in_asks_to_sign_in_again(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let config_dir = tempfile::tempdir().unwrap();
    cx.update(|cx| init_test_app(config_dir.path(), cx));
    let repo = TestRepo::new().unwrap();
    repo.write("a.txt", "one\n").unwrap();
    let head = repo.commit_all("Add widgets").unwrap().to_string();
    repo.git(&["remote", "add", "origin", REMOTE_URL]).unwrap();
    let accepted = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let server_accepted = accepted.clone();
    let server = Arc::new(
        MockServer::start(move |request, _| {
            if !server_accepted.load(std::sync::atomic::Ordering::SeqCst) {
                return reply(401, r#"{"message":"Bad credentials"}"#);
            }
            match request.path.as_str() {
                "/user" => reply(
                    200,
                    r#"{"login":"octo","id":1,"name":null,"avatar_url":"http://127.0.0.1:9/avatar"}"#,
                ),
                "/user/emails" => reply(200, "[]"),
                _ => repository_api(request, &head),
            }
        })
        .unwrap(),
    );
    cx.update(|cx| sign_in_as_octo(&server, cx));

    let (handle, workspace) = open_workspace(&repo, cx);
    cx.wait_for(handle, TIMEOUT, |window, _| {
        window
            .try_find(keyed_id("branch-item", "github:sign-in"))
            .is_some()
    })
    .await;
    let github = github_entity(&workspace, cx);
    assert!(cx.update(|cx| github.read(cx).sign_in_rejected()));

    // Signing the same account in again reloads the GitHub views.
    accepted.store(true, std::sync::atomic::Ordering::SeqCst);
    let sign_in = cx.update(|cx| {
        let profile_id = AppServices::global(cx).active_profile().id.clone();
        crate::github::finish_sign_in(
            profile_id,
            crate::github::SignInToken::Pasted("fresh-token".into()),
            cx,
        )
    });
    assert_eq!(sign_in.await.as_deref(), Ok("octo"));
    cx.wait_for(handle, TIMEOUT, |window, _| {
        window.try_find(keyed_id("branch-item", "pr:7")).is_some()
    })
    .await;
    assert!(cx.update(|cx| !github.read(cx).sign_in_rejected()));
}

#[gpui_kit::test]
async fn actions_runs_logs_and_pull_requests_come_from_github(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let config_dir = tempfile::tempdir().unwrap();
    cx.update(|cx| init_test_app(config_dir.path(), cx));
    let repo = TestRepo::new().unwrap();
    repo.write("a.txt", "one\n").unwrap();
    let head = repo.commit_all("Add widgets").unwrap().to_string();
    repo.git(&["remote", "add", "origin", REMOTE_URL]).unwrap();
    let route_head = head.clone();
    let server = Arc::new(
        MockServer::start(move |request, _| repository_api(request, &route_head)).unwrap(),
    );
    cx.update(|cx| sign_in_as_octo(&server, cx));

    let (handle, workspace) = open_workspace(&repo, cx);
    cx.wait_for(handle, TIMEOUT, |window, _| {
        window.try_find(keyed_id("branch-item", "pr:7")).is_some()
    })
    .await;
    let github = github_entity(&workspace, cx);
    let head_oid = ryft_git::Oid::from_str(&head).unwrap();
    let commit_state = cx.update(|cx| github.read(cx).checks(head_oid).map(|checks| checks.state));
    assert_eq!(commit_state, Some(ryft_github::CheckState::Failure));

    click_when_present(handle, keyed_id("branch-item", "run:101"), cx).await;
    click_when_present(handle, keyed_id("job-log", "202"), cx).await;
    cx.wait_for(handle, TIMEOUT, |window, cx| {
        window.try_find("job-log-close").is_some()
            && github
                .read(cx)
                .log()
                .is_some_and(|log| !log.lines.is_empty())
    })
    .await;
    let lines: Vec<String> = cx.update(|cx| {
        github
            .read(cx)
            .log()
            .unwrap()
            .lines
            .iter()
            .map(ToString::to_string)
            .collect()
    });
    assert_eq!(
        lines,
        [
            "##[group]Run cargo test",
            "test result: FAILED",
            "##[error]Process completed with exit code 101.",
        ]
    );

    click_when_present(handle, "workflow-run-rerun-failed".into(), cx).await;
    let rerun_server = server.clone();
    cx.wait_for(handle, TIMEOUT, move |_, _| {
        requested(
            &rerun_server,
            "POST",
            "/repos/acme/widgets/actions/runs/101/rerun-failed-jobs",
        )
        .is_some()
    })
    .await;
    let rerun = requested(
        &server,
        "POST",
        "/repos/acme/widgets/actions/runs/101/rerun-failed-jobs",
    )
    .unwrap();
    assert_eq!(rerun.headers["authorization"], "Bearer test-token");

    click_when_present(handle, keyed_id("branch-item", "pr:7"), cx).await;
    cx.wait_for(handle, TIMEOUT, |window, cx| {
        window.try_find("pull-request-checkout").is_some()
            && window.try_find("job-log-close").is_none()
            && github.read(cx).log().is_none()
    })
    .await;

    // The pull request's merge state and reviews load once it is selected.
    cx.wait_for(handle, TIMEOUT, |_, cx| {
        github
            .read(cx)
            .pull_detail(7)
            .is_some_and(|detail| detail.status.is_some() && detail.reviews.len() == 1)
    })
    .await;
    click_when_present(handle, "pull-request-merge".into(), cx).await;
    click_when_present(handle, "dialog-ok".into(), cx).await;
    let merge_server = server.clone();
    cx.wait_for(handle, TIMEOUT, move |_, _| {
        requested(&merge_server, "PUT", "/repos/acme/widgets/pulls/7/merge").is_some()
    })
    .await;
    let merge = requested(&server, "PUT", "/repos/acme/widgets/pulls/7/merge").unwrap();
    let body: serde_json::Value = serde_json::from_str(&merge.body).unwrap();
    assert_eq!(body, serde_json::json!({ "merge_method": "merge" }));

    // Issues get their own sidebar section and detail.
    click_when_present(handle, keyed_id("branch-item", "issue:12"), cx).await;
    cx.wait_for(handle, TIMEOUT, |window, _| {
        window.try_find("issue-create-branch").is_some()
    })
    .await;
}

#[gpui_kit::test]
async fn pull_request_files_open_diffs_and_reviews_carry_line_comments(cx: &mut TestAppContext) {
    use ryft_github::{NewReviewComment, ReviewSide};

    use crate::repository::{FileSource, OpenFile};

    cx.executor().allow_parking();
    let config_dir = tempfile::tempdir().unwrap();
    cx.update(|cx| init_test_app(config_dir.path(), cx));
    let repo = TestRepo::new().unwrap();
    repo.write("a.txt", "one\n").unwrap();
    let head = repo.commit_all("Add widgets").unwrap().to_string();
    repo.git(&["remote", "add", "origin", REMOTE_URL]).unwrap();
    let route_head = head.clone();
    let server = Arc::new(
        MockServer::start(move |request, _| repository_api(request, &route_head)).unwrap(),
    );
    cx.update(|cx| sign_in_as_octo(&server, cx));

    let (handle, workspace) = open_workspace(&repo, cx);
    click_when_present(handle, keyed_id("branch-item", "pr:7"), cx).await;
    let github = github_entity(&workspace, cx);
    cx.wait_for(handle, TIMEOUT, |_, cx| {
        github
            .read(cx)
            .pull_detail(7)
            .is_some_and(|detail| detail.files.is_some())
    })
    .await;
    click_when_present(handle, keyed_id("commit-file", "a.txt"), cx).await;
    let repository = cx.update(|cx| workspace.read(cx).repository().cloned().unwrap());
    cx.wait_for(handle, TIMEOUT, |window, cx| {
        repository.read(cx).open_file()
            == Some(&OpenFile {
                source: FileSource::PullRequest(7),
                path: "a.txt".into(),
                force: false,
            })
            && !window.find_all(("line", 0usize)).is_empty()
    })
    .await;

    let comment = NewReviewComment {
        path: "a.txt".into(),
        body: "Why uppercase?".into(),
        line: 2,
        side: ReviewSide::Right,
        start_line: None,
        start_side: None,
    };
    cx.update(|cx| github.update(cx, |github, cx| github.add_review_comment(7, comment, cx)));
    cx.wait_for(handle, TIMEOUT, |window, _| {
        window
            .try_find(keyed_id("review-draft-remove", "0"))
            .is_some()
    })
    .await;

    // octo wrote the pull request, so Comment is the only verdict offered.
    click_when_present(handle, "pull-request-review".into(), cx).await;
    click_when_present(handle, "dialog-ok".into(), cx).await;
    let review_server = server.clone();
    cx.wait_for(handle, TIMEOUT, move |_, _| {
        requested(
            &review_server,
            "POST",
            "/repos/acme/widgets/pulls/7/reviews",
        )
        .is_some()
    })
    .await;
    let review = requested(&server, "POST", "/repos/acme/widgets/pulls/7/reviews").unwrap();
    let body: serde_json::Value = serde_json::from_str(&review.body).unwrap();
    assert_eq!(
        body,
        serde_json::json!({
            "commit_id": head,
            "event": "COMMENT",
            "comments": [{
                "path": "a.txt",
                "body": "Why uppercase?",
                "line": 2,
                "side": "RIGHT"
            }]
        })
    );
    cx.wait_for(handle, TIMEOUT, |_, cx| {
        github.read(cx).review_drafts(7).is_empty()
    })
    .await;
}

#[test]
fn issue_branch_names_are_short_slugs() {
    use crate::github_view::issue_branch_name;
    assert_eq!(
        issue_branch_name(12, "Crash on start: can't open repo!"),
        "12-crash-on-start-can-t-open-repo"
    );
    assert_eq!(issue_branch_name(3, "???"), "issue-3");
}

#[gpui_kit::test]
async fn a_failed_run_on_the_current_branch_is_announced(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let config_dir = tempfile::tempdir().unwrap();
    cx.update(|cx| init_test_app(config_dir.path(), cx));
    let repo = TestRepo::new().unwrap();
    repo.write("a.txt", "one\n").unwrap();
    let head = repo.commit_all("Add widgets").unwrap().to_string();
    repo.git(&["remote", "add", "origin", REMOTE_URL]).unwrap();
    let finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let route_finished = finished.clone();
    let route_head = head.clone();
    let server = MockServer::start(move |request, _| {
        if request
            .path
            .starts_with("/repos/acme/widgets/actions/runs?")
            && !route_finished.load(std::sync::atomic::Ordering::SeqCst)
        {
            let running = run_json(&route_head)
                .replace(r#""status":"completed""#, r#""status":"in_progress""#)
                .replace(r#""conclusion":"failure""#, r#""conclusion":null"#);
            return reply(
                200,
                &format!(r#"{{"total_count":1,"workflow_runs":[{running}]}}"#),
            );
        }
        repository_api(request, &route_head)
    })
    .unwrap();
    cx.update(|cx| sign_in_as_octo(&server, cx));

    let (handle, workspace) = open_workspace(&repo, cx);
    cx.wait_for(handle, TIMEOUT, |window, _| {
        window
            .try_find(keyed_id("branch-item", "run:101"))
            .is_some()
    })
    .await;
    let github = github_entity(&workspace, cx);
    let events: std::rc::Rc<std::cell::RefCell<Vec<crate::github::GitHubEvent>>> =
        std::rc::Rc::default();
    let recorded = events.clone();
    let _subscription = cx.update(|cx| {
        cx.subscribe(&github, move |_, event: &crate::github::GitHubEvent, _| {
            recorded.borrow_mut().push(event.clone())
        })
    });
    finished.store(true, std::sync::atomic::Ordering::SeqCst);
    cx.update(|cx| github.update(cx, |github, cx| github.refresh(cx)));
    cx.wait_for(handle, TIMEOUT, |_, _| !events.borrow().is_empty())
        .await;
    let events = events.borrow();
    match &events[0] {
        crate::github::GitHubEvent::Failed { title, .. } => {
            assert_eq!(title.as_ref(), "CI #7 failed on main")
        }
        other => panic!("expected a failure, got {other:?}"),
    }
}

#[gpui_kit::test]
async fn create_pull_request_posts_the_current_branch(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let config_dir = tempfile::tempdir().unwrap();
    cx.update(|cx| init_test_app(config_dir.path(), cx));
    let repo = TestRepo::new().unwrap();
    repo.write("a.txt", "one\n").unwrap();
    repo.commit_all("Initial").unwrap();
    repo.git(&["branch", "-M", "main"]).unwrap();
    repo.git(&["checkout", "-b", "feature"]).unwrap();
    repo.write("b.txt", "feature\n").unwrap();
    let head = repo.commit_all("Add feature work").unwrap().to_string();
    repo.git(&["remote", "add", "origin", REMOTE_URL]).unwrap();
    // Pretend both branches were pushed so no network push is needed.
    repo.git(&["update-ref", "refs/remotes/origin/main", "main"])
        .unwrap();
    repo.git(&["update-ref", "refs/remotes/origin/feature", "feature"])
        .unwrap();
    repo.git(&["config", "branch.feature.remote", "origin"])
        .unwrap();
    repo.git(&["config", "branch.feature.merge", "refs/heads/feature"])
        .unwrap();
    let route_head = head.clone();
    let server = Arc::new(
        MockServer::start(move |request, _| repository_api(request, &route_head)).unwrap(),
    );
    cx.update(|cx| sign_in_as_octo(&server, cx));

    let (handle, workspace) = open_workspace(&repo, cx);
    cx.wait_for(handle, TIMEOUT, |window, _| {
        window.try_find(keyed_id("branch-item", "pr:7")).is_some()
            && window
                .try_find(keyed_id("commit-row", head.clone()))
                .is_some()
    })
    .await;
    cx.update_window(handle, |_, window, cx| {
        window.dispatch_action(
            Box::new(crate::CreatePullRequest {
                branch: Default::default(),
            }),
            cx,
        )
    })
    .unwrap();
    click_when_present(handle, "dialog-ok".into(), cx).await;
    let create_server = server.clone();
    cx.wait_for(handle, TIMEOUT, move |_, _| {
        requested(&create_server, "POST", "/repos/acme/widgets/pulls").is_some()
    })
    .await;
    let created = requested(&server, "POST", "/repos/acme/widgets/pulls").unwrap();
    let body: serde_json::Value = serde_json::from_str(&created.body).unwrap();
    assert_eq!(
        body,
        serde_json::json!({
            "title": "Add feature work",
            "head": "feature",
            "base": "main",
            "body": "",
            "draft": false,
        })
    );
    let repository = cx.update(|cx| workspace.read(cx).repository().cloned().unwrap());
    cx.wait_for(handle, TIMEOUT, |window, cx| {
        repository.read(cx).selection() == Some(Selection::PullRequest(8))
            && window.try_find("pull-request-checkout").is_some()
    })
    .await;
}

#[cfg(feature = "chatgpt-plan-preview")]
#[gpui_kit::test]
async fn ai_pr_draft_uses_remote_tracking_merge_base_and_never_publishes_until_create(
    cx: &mut TestAppContext,
) {
    cx.executor().allow_parking();
    let config = tempfile::tempdir().unwrap();
    let repo = TestRepo::new().unwrap();
    repo.write("common.txt", "common\n").unwrap();
    repo.commit_all("Initial").unwrap();
    repo.git(&["branch", "-M", "main"]).unwrap();
    repo.git(&["branch", "feature"]).unwrap();
    repo.write("base.txt", "base-only-marker\n").unwrap();
    repo.commit_all("Base-only subject").unwrap();
    repo.git(&["switch", "feature"]).unwrap();
    repo.write("change.txt", "feature-marker\n").unwrap();
    repo.write("excluded.txt", "excluded-by-details\n").unwrap();
    let head = repo.commit_all("Feature subject").unwrap().to_string();
    repo.write("staged.txt", "uncommitted-marker\n").unwrap();
    repo.git(&["add", "staged.txt"]).unwrap();
    repo.write("change.txt", "feature-marker\nworking-marker\n")
        .unwrap();
    repo.git(&["remote", "add", "origin", REMOTE_URL]).unwrap();
    for branch in ["main", "feature"] {
        repo.git(&[
            "update-ref",
            &format!("refs/remotes/origin/{branch}"),
            branch,
        ])
        .unwrap();
    }
    repo.git(&["config", "branch.feature.remote", "origin"])
        .unwrap();
    repo.git(&["config", "branch.feature.merge", "refs/heads/feature"])
        .unwrap();
    let route_head = head.clone();
    let server = Arc::new(
        MockServer::start(move |request, _| repository_api(request, &route_head)).unwrap(),
    );
    let ai = cx.update(|cx| {
        cx.set_reduce_motion(true);
        init_test_app(config.path(), cx);
        sign_in_as_octo(&server, cx);
        crate::ai::tests::mock_chatgpt(
            cx,
            serde_json::json!({
                "title": "Reviewed PR",
                "summary": "Explain the feature",
                "changes": ["Add feature output"],
            }),
        )
    });
    let (handle, _) = open_workspace(&repo, cx);
    cx.wait_for(handle, TIMEOUT, |window, _| {
        window
            .try_find(keyed_id("commit-row", head.clone()))
            .is_some()
            && window.try_find(keyed_id("branch-item", "pr:7")).is_some()
    })
    .await;
    cx.update_window(handle, |_, window, cx| {
        window.dispatch_action(
            Box::new(crate::CreatePullRequest {
                branch: Default::default(),
            }),
            cx,
        )
    })
    .unwrap();
    click_when_present(handle, "ai-generate-pr-draft".into(), cx).await;
    cx.wait_for(handle, TIMEOUT, |window, _| {
        window
            .try_find("ai-pr-send")
            .is_some_and(|button| button.disabled() != Some(true))
    })
    .await;
    repo.git(&["update-ref", "refs/remotes/origin/main", "feature~1"])
        .unwrap();
    click_when_present(handle, "ai-pr-send".into(), cx).await;
    cx.wait_for(handle, TIMEOUT, |window, _| {
        window.try_find("ai-pr-draft-error").is_some()
    })
    .await;
    assert!(ai.requests().is_empty());
    click_when_present(handle, "ai-pr-cancel".into(), cx).await;
    repo.git(&["update-ref", "refs/remotes/origin/main", "main"])
        .unwrap();
    for (previous_requests, invalidate) in [true, false].into_iter().enumerate() {
        click_when_present(handle, "ai-generate-pr-draft".into(), cx).await;
        cx.wait_for(handle, TIMEOUT, |window, _| {
            window
                .try_find("ai-pr-send")
                .is_some_and(|button| button.disabled() != Some(true))
        })
        .await;
        assert_eq!(ai.requests().len(), previous_requests);
        cx.update_window(handle, |_, window, _| {
            assert!(window.try_find("ai-pr-prompt").is_none());
        })
        .unwrap();
        if invalidate {
            click_when_present(handle, "ai-pr-details".into(), cx).await;
            cx.wait_for(handle, TIMEOUT, |window, _| {
                window.try_find("ai-pr-prompt").is_some()
            })
            .await;
            click_when_present(handle, keyed_id("ai-pr-path", "1"), cx).await;
            click_when_present(handle, "ai-pr-details".into(), cx).await;
            cx.wait_for(handle, TIMEOUT, |window, _| {
                window.try_find("ai-pr-prompt").is_none()
            })
            .await;
            assert_eq!(ai.requests().len(), previous_requests);
        }
        click_when_present(handle, "ai-pr-send".into(), cx).await;
        cx.wait_for(handle, TIMEOUT, |window, _| {
            window.try_find("ai-pr-preview").is_some()
        })
        .await;
        let requests = ai.requests();
        assert_eq!(requests.len(), previous_requests + 1);
        let payload = crate::ai::tests::chatgpt_evidence(requests.last().unwrap());
        assert!(payload.contains("feature-marker") && payload.contains("Feature subject"));
        assert_eq!(payload.contains("excluded-by-details"), !invalidate);
        for marker in [
            "base-only-marker",
            "Base-only subject",
            "uncommitted-marker",
            "working-marker",
        ] {
            assert!(!payload.contains(marker));
        }
        assert!(requested(&server, "POST", "/repos/acme/widgets/pulls").is_none());
        click_when_present(handle, "ai-pr-use-draft".into(), cx).await;
        assert!(requested(&server, "POST", "/repos/acme/widgets/pulls").is_none());
        if invalidate {
            repo.git(&["update-ref", "refs/remotes/origin/main", "feature~1"])
                .unwrap();
            click_when_present(handle, "dialog-ok".into(), cx).await;
            cx.wait_for(handle, TIMEOUT, |window, _| {
                window.try_find("ai-pr-keep").is_some()
            })
            .await;
            assert!(requested(&server, "POST", "/repos/acme/widgets/pulls").is_none());
            repo.git(&["update-ref", "refs/remotes/origin/main", "main"])
                .unwrap();
        }
    }
    click_when_present(handle, "dialog-ok".into(), cx).await;
    cx.wait_for(handle, TIMEOUT, |_, _| {
        requested(&server, "POST", "/repos/acme/widgets/pulls").is_some()
    })
    .await;
    let requests = server.requests();
    let posts: Vec<_> = requests
        .iter()
        .filter(|request| request.method == "POST" && request.path == "/repos/acme/widgets/pulls")
        .collect();
    assert_eq!(posts.len(), 1);
    let body: serde_json::Value = serde_json::from_str(&posts[0].body).unwrap();
    assert_eq!(body["title"], "Reviewed PR");
    assert_eq!(body["base"], "main");
    assert_eq!(body["head"], "feature");
    assert_eq!(
        body["body"],
        "## Summary\nExplain the feature\n\n## Changes\n- Add feature output\n\n## Testing\nNot verified in Ryft."
    );
}

#[gpui_kit::test]
async fn device_flow_signs_the_profile_in(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let config_dir = tempfile::tempdir().unwrap();
    cx.update(|cx| init_test_app(config_dir.path(), cx));
    let polls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let server_polls = polls.clone();
    let server = MockServer::start(move |request, _| {
        match (request.method.as_str(), request.path.as_str()) {
            ("POST", "/login/device/code") => reply(
                200,
                r#"{"device_code":"device-1","user_code":"WDJB-MJHT","verification_uri":"https://github.com/login/device","expires_in":900,"interval":1}"#,
            ),
            ("POST", "/login/oauth/access_token") => {
                if server_polls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                    reply(200, r#"{"error":"authorization_pending"}"#)
                } else {
                    reply(
                        200,
                        r#"{"access_token":"gho_device","token_type":"bearer","scope":"repo,workflow"}"#,
                    )
                }
            }
            ("GET", "/user") => reply(
                200,
                r#"{"login":"octo","id":42,"name":"Octo Cat","avatar_url":"http://127.0.0.1:9/avatar"}"#,
            ),
            ("GET", "/user/emails") => reply(
                200,
                r#"[{"email":"octo@example.com","primary":true,"verified":true}]"#,
            ),
            _ => reply(404, r#"{"message":"Not Found"}"#),
        }
    })
    .unwrap();
    cx.update(|cx| cx.global_mut::<AppServices>().github.endpoints = server.endpoints());
    let repo = TestRepo::new().unwrap();
    repo.write("a.txt", "one\n").unwrap();
    repo.commit_all("Initial").unwrap();

    let (handle, _workspace) = open_workspace(&repo, cx);
    cx.update_window(handle, |_, window, cx| {
        window.dispatch_action(Box::new(crate::SignInToGitHub), cx)
    })
    .unwrap();
    cx.wait_for(handle, TIMEOUT, |window, _| {
        window.try_find("github-open-device").is_some()
    })
    .await;
    cx.wait_for(handle, TIMEOUT, |_, cx| {
        AppServices::global(cx).active_profile().github.is_some()
    })
    .await;
    let (account, accounts, token) = cx.update(|cx| {
        let services = AppServices::global(cx);
        let profile = services.active_profile().clone();
        let token = services
            .secrets
            .get(&SecretKey {
                profile_id: profile.id.clone(),
                host: "github.com".into(),
                username: "octo".into(),
            })
            .unwrap();
        (profile.github, profile.https_accounts, token)
    });
    let account = account.unwrap();
    assert_eq!((account.login.as_str(), account.user_id), ("octo", 42));
    assert_eq!(account.name.as_deref(), Some("Octo Cat"));
    assert!(
        accounts
            .iter()
            .any(|https| https.host == "github.com" && https.username == "octo")
    );
    assert_eq!(token.as_deref(), Some("gho_device"));
    assert!(polls.load(std::sync::atomic::Ordering::SeqCst) >= 2);
    cx.wait_for(handle, TIMEOUT, |window, cx| !window.has_active_dialog(cx))
        .await;
}

fn repository_list_requests(server: &MockServer) -> usize {
    server
        .requests()
        .iter()
        .filter(|request| request.path.starts_with("/user/repos"))
        .count()
}

fn shows_repository(
    handle: AnyWindowHandle,
    full_name: &'static str,
    cx: &mut TestAppContext,
) -> bool {
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window
            .try_find(keyed_id("github-repository", full_name))
            .is_some()
    })
    .unwrap()
}

#[gpui_kit::test]
async fn clone_dialog_keeps_repositories_and_refreshes_on_request(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let config_dir = tempfile::tempdir().unwrap();
    cx.update(|cx| init_test_app(config_dir.path(), cx));
    // 0: one repository, 1: a second one was created, 2: GitHub fails.
    let stage = Arc::new(AtomicUsize::new(0));
    let route_stage = stage.clone();
    let server = MockServer::start(move |request, _| {
        if !request.path.starts_with("/user/repos") {
            return reply(404, r#"{"message":"Not Found"}"#);
        }
        match route_stage.load(Ordering::SeqCst) {
            0 => reply(200, &format!("[{REPOSITORY_JSON}]")),
            1 => reply(
                200,
                &format!(
                    "[{},{REPOSITORY_JSON}]",
                    REPOSITORY_JSON.replace("widgets", "gadgets")
                ),
            ),
            _ => reply(500, r#"{"message":"Server Error"}"#),
        }
    })
    .unwrap();
    cx.update(|cx| sign_in_as_octo(&server, cx));
    let repo = TestRepo::new().unwrap();
    repo.write("a.txt", "one\n").unwrap();
    repo.commit_all("Initial").unwrap();
    let (handle, workspace) = open_workspace(&repo, cx);
    let open_clone = |cx: &mut TestAppContext| {
        cx.update_window(handle, |_, window, cx| {
            crate::dialogs::open_clone(workspace.downgrade(), window, cx)
        })
        .unwrap();
    };

    open_clone(cx);
    cx.wait_for(handle, TIMEOUT, |window, _| {
        window
            .try_find(keyed_id("github-repository", "acme/widgets"))
            .is_some()
    })
    .await;
    assert_eq!(repository_list_requests(&server), 1);

    // Opening the dialog again lists them without asking GitHub.
    cx.update_window(handle, |_, window, cx| window.close_dialog(cx))
        .unwrap();
    cx.wait_for(handle, TIMEOUT, |window, _| {
        window
            .try_find(keyed_id("github-repository", "acme/widgets"))
            .is_none()
    })
    .await;
    open_clone(cx);
    assert!(shows_repository(handle, "acme/widgets", cx));
    assert_eq!(repository_list_requests(&server), 1);

    stage.store(1, Ordering::SeqCst);
    click_when_present(handle, "clone-refresh-repositories".into(), cx).await;
    cx.wait_for(handle, TIMEOUT, |window, _| {
        window
            .try_find(keyed_id("github-repository", "acme/gadgets"))
            .is_some()
    })
    .await;
    assert_eq!(repository_list_requests(&server), 2);
    let saved = cx.update(|cx| {
        AppServices::global(cx)
            .config
            .cache_directory()
            .join("repositories")
            .join("octo.json")
    });
    cx.wait_for(handle, TIMEOUT, move |_, _| {
        std::fs::read_to_string(&saved).is_ok_and(|json| json.contains("acme/gadgets"))
    })
    .await;

    // A failed refresh keeps the list and says why.
    stage.store(2, Ordering::SeqCst);
    click_when_present(handle, "clone-refresh-repositories".into(), cx).await;
    cx.wait_for(handle, TIMEOUT, |window, _| {
        gpui_kit::base::test_support::texts(window)
            .iter()
            .any(|snapshot| snapshot.text() == "Server Error")
    })
    .await;
    assert!(shows_repository(handle, "acme/gadgets", cx));
    assert_eq!(repository_list_requests(&server), 3);
}

/// Commits the working tree signed with a new SSH key in the repository's
/// HOME, as git would for a profile that signs.
fn commit_signed(repo: &TestRepo, message: &str) -> ryft_git::Oid {
    let ssh_keygen = ryft_git::SigningTools::detect(&repo.git)
        .ssh_keygen
        .expect("ssh-keygen is installed")
        .path;
    let private_key = repo.home().join("signing_key");
    ryft_git::generate_ssh_key(&ssh_keygen, &private_key, "test@ryft.dev", None).unwrap();
    repo.git(&["add", "-A"]).unwrap();
    let mut context = repo.context();
    context.config_overrides.extend([
        ("gpg.format".to_string(), "ssh".to_string()),
        (
            "user.signingkey".to_string(),
            format!("{}.pub", private_key.display()),
        ),
        (
            "gpg.ssh.program".to_string(),
            ssh_keygen.display().to_string(),
        ),
    ]);
    repo.git
        .run(
            repo.workdir(),
            &["commit", "-q", "-S", "-m", message].map(std::ffi::OsStr::new),
            &context,
            ryft_git::RunOptions::default(),
        )
        .unwrap();
    repo.head().unwrap()
}

#[gpui_kit::test]
async fn signed_commits_show_githubs_verdict(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let config_dir = tempfile::tempdir().unwrap();
    cx.update(|cx| init_test_app(config_dir.path(), cx));
    let repo = TestRepo::new().unwrap();
    repo.write("a.txt", "one\n").unwrap();
    let head = commit_signed(&repo, "Add widgets").to_string();
    repo.git(&["remote", "add", "origin", REMOTE_URL]).unwrap();
    let route_head = head.clone();
    let verdict_path = format!("/repos/acme/widgets/commits/{head}");
    let server = MockServer::start(move |request, _| {
        if request.method == "GET" && request.path == verdict_path {
            reply(
                200,
                r#"{"commit":{"verification":{"verified":true,"reason":"valid"}}}"#,
            )
        } else {
            repository_api(request, &route_head)
        }
    })
    .unwrap();
    cx.update(|cx| sign_in_as_octo(&server, cx));

    let (handle, _workspace) = open_workspace(&repo, cx);
    cx.wait_for(handle, TIMEOUT, move |window, _| {
        window
            .try_find(keyed_id("commit-signature-icon", head.clone()))
            .is_some()
            && gpui_kit::base::test_support::texts(window)
                .iter()
                .any(|snapshot| snapshot.text() == "Verified")
    })
    .await;
}

const PUBLIC_KEY: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIRyftTestKey test@ryft.dev";

/// Opens Settings → Profiles for a profile signed in as octo that signs with
/// an SSH key GitHub answers `/user/ssh_signing_keys` for with `list_status`.
async fn open_signing_settings(
    list_status: u16,
    cx: &mut TestAppContext,
) -> (AnyWindowHandle, MockServer, tempfile::TempDir) {
    cx.executor().allow_parking();
    let config_dir = tempfile::tempdir().unwrap();
    cx.update(|cx| init_test_app(config_dir.path(), cx));
    let public_key = config_dir.path().join("signing.pub");
    std::fs::write(&public_key, format!("{PUBLIC_KEY}\n")).unwrap();
    let server = MockServer::start(move |request, _| {
        match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/user/ssh_signing_keys?per_page=100") if list_status == 200 => {
                reply(200, "[]")
            }
            ("GET", "/user/ssh_signing_keys?per_page=100") => {
                reply(list_status, r#"{"message":"Not Found"}"#)
            }
            ("POST", "/user/ssh_signing_keys") => reply(
                201,
                &format!(r#"{{"id":1,"key":"{PUBLIC_KEY}","title":"test@ryft.dev (Ryft)"}}"#),
            ),
            ("GET", "/user/emails") => reply(200, "[]"),
            _ => reply(404, r#"{"message":"Not Found"}"#),
        }
    })
    .unwrap();
    cx.update(|cx| {
        sign_in_as_octo(&server, cx);
        AppServices::update_profiles(cx, |profiles, _| {
            for profile in &mut profiles.profiles {
                profile.signing = Some(ryft_config::SigningConfig {
                    format: ryft_config::SigningFormat::Ssh,
                    key: public_key.display().to_string(),
                    sign_commits: true,
                    sign_tags: true,
                });
            }
        });
    });
    let (handle, _) = cx.update(|cx| {
        gpui_kit::open_window(gpui_kit::WindowOptions::default(), cx, |window, cx| {
            cx.new(|cx| {
                crate::settings_window::SettingsView::new(
                    crate::settings_window::SettingsPage::Profiles,
                    window,
                    cx,
                )
            })
        })
        .unwrap()
    });
    (handle, server, config_dir)
}

#[gpui_kit::test]
async fn signing_keys_are_added_to_github(cx: &mut TestAppContext) {
    let (handle, server, _config_dir) = open_signing_settings(200, cx).await;
    crate::settings_window::ui_tests::click_scrolled_into_view(cx, handle, "signing-add-to-github")
        .await;
    cx.wait_for(handle, TIMEOUT, |window, _| {
        gpui_kit::base::test_support::texts(window)
            .iter()
            .any(|snapshot| snapshot.text() == "Added to octo")
    })
    .await;
    let post = requested(&server, "POST", "/user/ssh_signing_keys").unwrap();
    let body: serde_json::Value = serde_json::from_str(&post.body).unwrap();
    assert_eq!(body["key"], PUBLIC_KEY);
    assert_eq!(body["title"], "test@ryft.dev (Ryft)");
}

#[gpui_kit::test]
async fn a_sign_in_without_the_key_scope_asks_to_sign_in_again(cx: &mut TestAppContext) {
    let (handle, _server, _config_dir) = open_signing_settings(404, cx).await;
    cx.wait_for(handle, TIMEOUT, |window, _| {
        window.try_find("signing-sign-in-again").is_some()
    })
    .await;
}

const RUNS_PATH: &str = "/repos/acme/widgets/actions/runs?";
const PULLS_PATH: &str = "/repos/acme/widgets/pulls?";
const ISSUES_PATH: &str = "/repos/acme/widgets/issues?";

fn count_requests(server: &MockServer, prefix: &str) -> usize {
    server
        .requests()
        .iter()
        .filter(|request| request.method == "GET" && request.path.starts_with(prefix))
        .count()
}

/// The acme/widgets API with a workflow run that is still in progress.
fn running_api(request: &Recorded, head: &str) -> Reply {
    if request.path.starts_with(RUNS_PATH) {
        let running = run_json(head)
            .replace(r#""status":"completed""#, r#""status":"in_progress""#)
            .replace(r#""conclusion":"failure""#, r#""conclusion":null"#);
        return reply(
            200,
            &format!(r#"{{"total_count":1,"workflow_runs":[{running}]}}"#),
        );
    }
    repository_api(request, head)
}

#[gpui_kit::test]
async fn polling_a_running_workflow_fetches_only_runs(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let config_dir = tempfile::tempdir().unwrap();
    cx.update(|cx| init_test_app(config_dir.path(), cx));
    let repo = TestRepo::new().unwrap();
    repo.write("a.txt", "one\n").unwrap();
    let head = repo.commit_all("Add widgets").unwrap().to_string();
    repo.git(&["remote", "add", "origin", REMOTE_URL]).unwrap();
    let server =
        Arc::new(MockServer::start(move |request, _| running_api(request, &head)).unwrap());
    cx.update(|cx| sign_in_as_octo(&server, cx));

    let (handle, _workspace) = open_workspace(&repo, cx);
    cx.wait_for(handle, TIMEOUT, |window, _| {
        window.try_find(keyed_id("branch-item", "pr:7")).is_some()
            && window
                .try_find(keyed_id("branch-item", "run:101"))
                .is_some()
    })
    .await;
    let pulls = count_requests(&server, PULLS_PATH);
    let issues = count_requests(&server, ISSUES_PATH);
    for tick in 1..=3 {
        let runs = count_requests(&server, RUNS_PATH);
        cx.executor().advance_clock(Duration::from_secs(10));
        let poll_server = server.clone();
        cx.wait_for(handle, TIMEOUT, move |_, _| {
            count_requests(&poll_server, RUNS_PATH) > runs
        })
        .await;
        assert_eq!(count_requests(&server, PULLS_PATH), pulls, "tick {tick}");
        assert_eq!(count_requests(&server, ISSUES_PATH), issues, "tick {tick}");
    }
}

#[gpui_kit::test]
async fn tabs_of_one_github_repository_share_requests(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let config_dir = tempfile::tempdir().unwrap();
    cx.update(|cx| init_test_app(config_dir.path(), cx));
    let repos: Vec<TestRepo> = (0..2)
        .map(|ix| {
            let repo = TestRepo::new().unwrap();
            repo.write("a.txt", &format!("{ix}\n")).unwrap();
            repo.commit_all("Add widgets").unwrap();
            repo.git(&["remote", "add", "origin", REMOTE_URL]).unwrap();
            repo
        })
        .collect();
    let head = repos[0].head().unwrap().to_string();
    let server =
        Arc::new(MockServer::start(move |request, _| repository_api(request, &head)).unwrap());
    cx.update(|cx| sign_in_as_octo(&server, cx));

    let (handle, workspace) = open_workspace(&repos[0], cx);
    cx.wait_for(handle, TIMEOUT, |window, _| {
        window.try_find(keyed_id("branch-item", "pr:7")).is_some()
    })
    .await;
    let second = repos[1].workdir().to_path_buf();
    cx.update_window(handle, |_, window, cx| {
        workspace.update(cx, |workspace, cx| {
            workspace.open_path(second, RepositorySource::Recent, window, cx)
        })
    })
    .unwrap();
    cx.wait_for(handle, TIMEOUT, |window, cx| {
        workspace.read(cx).tab_count() == 2
            && workspace
                .read(cx)
                .repository()
                .is_some_and(|repository| repository.read(cx).workdir() == repos[1].workdir())
            && window.try_find(keyed_id("branch-item", "pr:7")).is_some()
    })
    .await;
    cx.update_window(handle, |_, window, cx| {
        window.dispatch_action(Box::new(crate::PreviousTab), cx)
    })
    .unwrap();
    cx.wait_for(handle, TIMEOUT, |window, cx| {
        workspace
            .read(cx)
            .repository()
            .is_some_and(|repository| repository.read(cx).workdir() == repos[0].workdir())
            && window.try_find(keyed_id("branch-item", "pr:7")).is_some()
    })
    .await;

    let githubs = cx.update(|cx| workspace.read(cx).tab_githubs());
    for github in &githubs {
        cx.update(|cx| {
            let github = github.read(cx);
            assert_eq!(github.pulls().len(), 1);
            assert_eq!(github.issues().len(), 1);
            assert_eq!(github.runs().len(), 1);
        });
    }
    assert_eq!(count_requests(&server, RUNS_PATH), 1);
    assert_eq!(count_requests(&server, PULLS_PATH), 1);
    assert_eq!(count_requests(&server, ISSUES_PATH), 1);
    let repository_requests = server
        .requests()
        .iter()
        .filter(|request| request.path == "/repos/acme/widgets")
        .count();
    assert_eq!(repository_requests, 1);
}
