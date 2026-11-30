use std::sync::{Arc, Mutex};

use ryft_github::{
    CommitVerification, DevicePoll, GitHubClient, GitHubError, MergeMethod, NewPullRequest,
    NewReview, NewReviewComment, Release, ReleaseAsset, RepoSlug, ReviewEvent, ReviewSide,
    SshSigningKey, TokenGrant, download_to_file, latest_release, poll_device_code,
    refresh_access_token, request_device_code, review_summary,
    test_support::{MockServer, Reply, reply},
};

fn repository_json(name: &str, pushed_at: &str) -> String {
    format!(
        r#"{{"full_name":"octo/{name}","name":"{name}","owner":{{"login":"octo"}},"private":true,"description":null,"clone_url":"https://github.com/octo/{name}.git","ssh_url":"git@github.com:octo/{name}.git","html_url":"https://github.com/octo/{name}","default_branch":"main","pushed_at":"{pushed_at}"}}"#
    )
}

fn slug() -> RepoSlug {
    RepoSlug {
        owner: "octo".into(),
        name: "app".into(),
    }
}

#[test]
fn repositories_fetch_every_page_with_the_token() {
    let server = MockServer::start(|request, base| {
        if request.path.ends_with("&page=2") {
            reply(
                200,
                &format!("[{}]", repository_json("newer", "2026-11-02T00:00:00Z")),
            )
        } else if request.path.ends_with("&page=3") {
            // "pushed" moved to page 1 while the pages loaded; this copy is stale.
            reply(
                200,
                &format!(
                    "[{},{}]",
                    repository_json("older", "2026-01-01T00:00:00Z"),
                    repository_json("pushed", "2026-03-01T00:00:00Z")
                ),
            )
        } else {
            Reply {
                status: 200,
                headers: vec![(
                    "Link".into(),
                    format!(
                        r#"<{base}/user/repos?per_page=50&page=2>; rel="next", <{base}/user/repos?per_page=50&page=3>; rel="last""#
                    ),
                )],
                body: format!("[{}]", repository_json("pushed", "2026-11-04T00:00:00Z")),
            }
        }
    })
    .unwrap();
    let client = GitHubClient::new(server.endpoints(), "secret-token".into());
    let repositories = client.repositories().unwrap();
    let names: Vec<_> = repositories.iter().map(|repo| repo.name.as_str()).collect();
    assert_eq!(names, vec!["pushed", "newer", "older"]);
    assert_eq!(
        repositories[0].pushed_at.as_deref(),
        Some("2026-11-04T00:00:00Z")
    );
    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    for request in &requests {
        assert!(
            request
                .path
                .starts_with("/user/repos?per_page=50&sort=pushed")
        );
        assert_eq!(request.headers["authorization"], "Bearer secret-token");
        assert_eq!(request.headers["accept"], "application/vnd.github+json");
        assert!(request.headers["user-agent"].starts_with("Ryft/"));
    }
}

#[test]
fn errors_are_classified() {
    let server = MockServer::start(|request, _| match request.path.as_str() {
        "/user" => reply(401, r#"{"message":"Bad credentials"}"#),
        "/repos/octo/app/pulls" => reply(
            422,
            r#"{"message":"Validation Failed","errors":[{"message":"A pull request already exists for octo:feature."}]}"#,
        ),
        _ => Reply {
            status: 403,
            headers: vec![("x-ratelimit-remaining".into(), "0".into())],
            body: r#"{"message":"API rate limit exceeded"}"#.into(),
        },
    })
    .unwrap();
    let client = GitHubClient::new(server.endpoints(), "token".into());
    assert!(matches!(
        client.current_user(),
        Err(GitHubError::Unauthorized)
    ));
    assert!(matches!(
        client.workflow_runs(&slug()),
        Err(GitHubError::RateLimited)
    ));
    let created = client.create_pull_request(
        &slug(),
        &NewPullRequest {
            title: "Add feature".into(),
            head: "feature".into(),
            base: "main".into(),
            body: "Body".into(),
            draft: true,
        },
    );
    match created {
        Err(GitHubError::Api { status, message }) => {
            assert_eq!(status, 422);
            assert_eq!(
                message,
                "Validation Failed: A pull request already exists for octo:feature."
            );
        }
        other => panic!("expected an API error, got {other:?}"),
    }
    let post = server
        .requests()
        .into_iter()
        .find(|request| request.method == "POST")
        .unwrap();
    let body: serde_json::Value = serde_json::from_str(&post.body).unwrap();
    assert_eq!(body["head"], "feature");
    assert_eq!(body["draft"], true);
}

#[test]
fn pull_request_files_and_reviews() {
    let server = MockServer::start(|request, _| match request.method.as_str() {
        "GET" => reply(
            200,
            r#"[{"filename":"new.rs","status":"renamed","previous_filename":"old.rs","additions":1,"deletions":2,"patch":"@@ -1 +1 @@\n-a\n+b"}]"#,
        ),
        _ => reply(200, r#"{"id":1}"#),
    })
    .unwrap();
    let client = GitHubClient::new(server.endpoints(), "token".into());
    let files = client.pull_request_files(&slug(), 7).unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].filename, "new.rs");
    assert_eq!(files[0].status, "renamed");
    assert_eq!(files[0].previous_filename.as_deref(), Some("old.rs"));
    assert_eq!((files[0].additions, files[0].deletions), (1, 2));
    assert_eq!(files[0].patch.as_deref(), Some("@@ -1 +1 @@\n-a\n+b"));

    client
        .submit_review(
            &slug(),
            7,
            &NewReview {
                commit_id: "abc".into(),
                event: ReviewEvent::RequestChanges,
                body: "x".into(),
                comments: vec![NewReviewComment {
                    path: "a".into(),
                    body: "c".into(),
                    line: 3,
                    side: ReviewSide::Right,
                    start_line: Some(1),
                    start_side: Some(ReviewSide::Right),
                }],
            },
        )
        .unwrap();
    client
        .submit_review(
            &slug(),
            7,
            &NewReview {
                commit_id: "abc".into(),
                event: ReviewEvent::Approve,
                body: String::new(),
                comments: Vec::new(),
            },
        )
        .unwrap();
    let requests = server.requests();
    assert!(
        requests[0]
            .path
            .starts_with("/repos/octo/app/pulls/7/files")
    );
    let posts: Vec<serde_json::Value> = requests
        .iter()
        .filter(|request| request.method == "POST")
        .map(|request| {
            assert_eq!(request.path, "/repos/octo/app/pulls/7/reviews");
            serde_json::from_str(&request.body).unwrap()
        })
        .collect();
    assert_eq!(
        posts,
        [
            serde_json::json!({
                "commit_id": "abc",
                "event": "REQUEST_CHANGES",
                "body": "x",
                "comments": [{
                    "path": "a",
                    "body": "c",
                    "line": 3,
                    "side": "RIGHT",
                    "start_line": 1,
                    "start_side": "RIGHT"
                }]
            }),
            serde_json::json!({ "commit_id": "abc", "event": "APPROVE" }),
        ]
    );
}

#[test]
fn job_logs_follow_the_redirect_without_the_token() {
    let server = MockServer::start(|request, base| {
        if request.path == "/repos/octo/app/actions/jobs/9/logs" {
            Reply {
                status: 302,
                headers: vec![("Location".into(), format!("{base}/storage/job-9.txt"))],
                body: String::new(),
            }
        } else {
            reply(200, "2026-11-14T10:00:00.0000000Z line one\nline two\n")
        }
    })
    .unwrap();
    let client = GitHubClient::new(server.endpoints(), "token".into());
    let log = client.job_log(&slug(), 9).unwrap();
    assert!(log.contains("line one"));
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].path, "/storage/job-9.txt");
    assert!(!requests[1].headers.contains_key("authorization"));
}

#[test]
fn latest_release_reads_tag_and_assets() {
    let server = MockServer::start(|request, _| {
        if request.path == "/repos/octo/app/releases/latest" {
            reply(
                200,
                r#"{"tag_name":"v0.2.0","name":null,"html_url":"https://github.com/octo/app/releases/tag/v0.2.0","draft":false,"assets":[{"name":"App-0.2.0-macos-arm64.zip","browser_download_url":"https://github.com/octo/app/releases/download/v0.2.0/App-0.2.0-macos-arm64.zip","size":1024,"state":"uploaded","digest":"sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"},{"name":"App-0.2.0-windows-x86_64-setup.exe","browser_download_url":"https://github.com/octo/app/releases/download/v0.2.0/App-0.2.0-windows-x86_64-setup.exe","size":2048,"content_type":"application/octet-stream"}]}"#,
            )
        } else {
            reply(404, r#"{"message":"Not Found"}"#)
        }
    })
    .unwrap();
    let release = latest_release(&server.endpoints(), &slug()).unwrap();
    assert_eq!(
        release,
        Release {
            tag_name: "v0.2.0".into(),
            name: None,
            html_url: "https://github.com/octo/app/releases/tag/v0.2.0".into(),
            assets: vec![
                ReleaseAsset {
                    name: "App-0.2.0-macos-arm64.zip".into(),
                    browser_download_url:
                        "https://github.com/octo/app/releases/download/v0.2.0/App-0.2.0-macos-arm64.zip"
                            .into(),
                    size: 1024,
                    digest: Some(
                        "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
                            .into()
                    ),
                },
                ReleaseAsset {
                    name: "App-0.2.0-windows-x86_64-setup.exe".into(),
                    browser_download_url:
                        "https://github.com/octo/app/releases/download/v0.2.0/App-0.2.0-windows-x86_64-setup.exe"
                            .into(),
                    size: 2048,
                    digest: None,
                },
            ],
        }
    );
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/repos/octo/app/releases/latest");
}

#[test]
fn latest_release_without_releases_is_not_found() {
    let server = MockServer::start(|_, _| reply(404, r#"{"message":"Not Found"}"#)).unwrap();
    assert!(matches!(
        latest_release(&server.endpoints(), &slug()),
        Err(GitHubError::Api { status: 404, .. })
    ));
}

#[test]
fn download_to_file_reports_progress_and_leaves_no_partial_file() {
    let server = MockServer::start(|request, _| {
        if request.path == "/asset" {
            reply(200, "installer bytes")
        } else {
            reply(404, "")
        }
    })
    .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let destination = directory.path().join("setup.exe");
    let mut progress = Vec::new();
    download_to_file(
        &format!("{}/asset", server.base()),
        &destination,
        |done, total| progress.push((done, total)),
    )
    .unwrap();
    assert_eq!(
        std::fs::read_to_string(&destination).unwrap(),
        "installer bytes"
    );
    assert_eq!(progress.last(), Some(&(15, Some(15))));
    let partial_files: Vec<_> = std::fs::read_dir(directory.path())
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "part"))
        .collect();
    assert!(partial_files.is_empty());
}

#[test]
fn device_flow_polls_until_authorized() {
    let polls = Arc::new(Mutex::new(0));
    let counter = polls.clone();
    let server = MockServer::start(move |request, _| match request.path.as_str() {
        "/login/device/code" => reply(
            200,
            r#"{"device_code":"dev","user_code":"ABCD-1234","verification_uri":"https://github.com/login/device","expires_in":900,"interval":5}"#,
        ),
        _ => {
            let mut count = counter.lock().unwrap();
            *count += 1;
            match *count {
                1 => reply(200, r#"{"error":"authorization_pending"}"#),
                2 => reply(200, r#"{"error":"slow_down","interval":10}"#),
                _ => reply(
                    200,
                    r#"{"access_token":"gho_new","expires_in":28800,"refresh_token":"ghr_new","refresh_token_expires_in":15897600,"token_type":"bearer","scope":"repo"}"#,
                ),
            }
        }
    })
    .unwrap();
    let endpoints = server.endpoints();
    let code = request_device_code(&endpoints, "client", "repo workflow").unwrap();
    assert_eq!(code.user_code, "ABCD-1234");
    assert_eq!(
        poll_device_code(&endpoints, "client", &code.device_code).unwrap(),
        DevicePoll::Pending
    );
    assert_eq!(
        poll_device_code(&endpoints, "client", &code.device_code).unwrap(),
        DevicePoll::SlowDown(10)
    );
    assert_eq!(
        poll_device_code(&endpoints, "client", &code.device_code).unwrap(),
        DevicePoll::Authorized(TokenGrant {
            access_token: "gho_new".into(),
            expires_in: Some(28800),
            refresh_token: Some("ghr_new".into()),
        })
    );
    let requests = server.requests();
    assert!(requests[0].body.contains("client_id=client"));
    assert!(
        requests[0].body.contains("scope=repo+workflow")
            || requests[0].body.contains("scope=repo%20workflow")
    );
    assert!(
        requests[1]
            .body
            .contains("grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Adevice_code")
    );
}

#[test]
fn refreshing_rotates_the_token_pair() {
    let server = MockServer::start(|request, _| {
        if request.body.contains("refresh_token=ghr_old") {
            reply(
                200,
                r#"{"access_token":"gho_fresh","expires_in":28800,"refresh_token":"ghr_fresh","refresh_token_expires_in":15897600,"token_type":"bearer"}"#,
            )
        } else {
            reply(
                200,
                r#"{"error":"bad_refresh_token","error_description":"The refresh token passed is incorrect or expired."}"#,
            )
        }
    })
    .unwrap();
    let endpoints = server.endpoints();
    assert_eq!(
        refresh_access_token(&endpoints, "client", "ghr_old").unwrap(),
        TokenGrant {
            access_token: "gho_fresh".into(),
            expires_in: Some(28800),
            refresh_token: Some("ghr_fresh".into()),
        }
    );
    let request = &server.requests()[0];
    assert_eq!(request.path, "/login/oauth/access_token");
    assert!(request.body.contains("client_id=client"));
    assert!(request.body.contains("grant_type=refresh_token"));
    assert!(!request.body.contains("client_secret"));
    assert!(matches!(
        refresh_access_token(&endpoints, "client", "ghr_used"),
        Err(GitHubError::Unauthorized)
    ));
}

#[test]
fn pull_requests_merge_close_reviews_and_issues() {
    let server = MockServer::start(|request, _| {
        match (request.method.as_str(), request.path.as_str()) {
            ("PUT", "/repos/octo/app/pulls/5/merge") => reply(200, r#"{"merged":true}"#),
            ("PATCH", "/repos/octo/app/pulls/6") => reply(200, r#"{"state":"closed"}"#),
            ("GET", "/repos/octo/app/pulls/5") => reply(
                200,
                r#"{"mergeable":false,"mergeable_state":"dirty","merged":false}"#,
            ),
            ("GET", "/repos/octo/app/pulls/5/reviews?per_page=100") => reply(
                200,
                r#"[{"user":{"login":"ann"},"state":"CHANGES_REQUESTED"},{"user":{"login":"bob"},"state":"COMMENTED"},{"user":{"login":"ann"},"state":"APPROVED"},{"user":{"login":"cy"},"state":"CHANGES_REQUESTED"}]"#,
            ),
            ("GET", path) if path.starts_with("/repos/octo/app/issues?") => reply(
                200,
                r#"[{"number":9,"title":"Crash on start","html_url":"u","user":{"login":"ann"},"labels":[{"name":"bug","color":"d73a4a"}],"body":"Steps","created_at":"c","comments":2},{"number":5,"title":"A pull request","html_url":"u","user":{"login":"ann"},"body":null,"created_at":"c","pull_request":{"url":"x"}}]"#,
            ),
            _ => reply(404, r#"{"message":"Not Found"}"#),
        }
    })
    .unwrap();
    let client = GitHubClient::new(server.endpoints(), "token".into());
    let slug = RepoSlug {
        owner: "octo".into(),
        name: "app".into(),
    };
    client
        .merge_pull_request(&slug, 5, MergeMethod::Squash)
        .unwrap();
    client.close_pull_request(&slug, 6).unwrap();
    let requests = server.requests();
    let body = |index: usize| -> serde_json::Value {
        serde_json::from_str(&requests[index].body).unwrap()
    };
    assert_eq!(body(0), serde_json::json!({ "merge_method": "squash" }));
    assert_eq!(requests[1].method, "PATCH");
    assert_eq!(body(1), serde_json::json!({ "state": "closed" }));

    let status = client.pull_request_status(&slug, 5).unwrap();
    assert_eq!(
        (status.mergeable, status.mergeable_state.as_str()),
        (Some(false), "dirty")
    );
    let reviews = client.reviews(&slug, 5).unwrap();
    assert_eq!(
        review_summary(&reviews),
        [
            ("ann".to_string(), "APPROVED".to_string()),
            ("cy".to_string(), "CHANGES_REQUESTED".to_string()),
        ]
    );
    let issues = client.issues(&slug).unwrap();
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].labels[0].name, "bug");
    assert_eq!(issues[0].comments, 2);
}

#[test]
fn ssh_signing_keys_are_listed_and_added() {
    let server = MockServer::start(|request, _| match request.method.as_str() {
        "POST" => reply(
            201,
            r#"{"id":7,"key":"ssh-ed25519 AAAAnew","title":"laptop (Ryft)","created_at":"2026-01-01T00:00:00Z"}"#,
        ),
        _ => reply(
            200,
            r#"[{"id":3,"key":"ssh-ed25519 AAAAold","title":"old","created_at":"2025-01-01T00:00:00Z"}]"#,
        ),
    })
    .unwrap();
    let client = GitHubClient::new(server.endpoints(), "token".into());
    let keys = client.ssh_signing_keys().unwrap();
    assert_eq!(
        keys,
        [SshSigningKey {
            id: 3,
            key: "ssh-ed25519 AAAAold".into(),
            title: "old".into(),
        }]
    );
    let added = client
        .add_ssh_signing_key("laptop (Ryft)", "ssh-ed25519 AAAAnew")
        .unwrap();
    assert_eq!(added.id, 7);
    let post = server
        .requests()
        .into_iter()
        .find(|request| request.method == "POST")
        .unwrap();
    assert_eq!(post.path, "/user/ssh_signing_keys");
    let body: serde_json::Value = serde_json::from_str(&post.body).unwrap();
    assert_eq!(
        body,
        serde_json::json!({"title": "laptop (Ryft)", "key": "ssh-ed25519 AAAAnew"})
    );
}

#[test]
fn signing_key_endpoints_report_a_missing_scope() {
    let server = MockServer::start(|_, _| reply(404, r#"{"message":"Not Found"}"#)).unwrap();
    let client = GitHubClient::new(server.endpoints(), "token".into());
    assert!(matches!(
        client.ssh_signing_keys(),
        Err(GitHubError::MissingScope("write:ssh_signing_key"))
    ));
    assert!(matches!(
        client.gpg_keys(),
        Err(GitHubError::MissingScope("write:gpg_key"))
    ));
    assert_eq!(client.emails().unwrap(), None);
}

#[test]
fn commit_verifications_are_decoded() {
    let server = MockServer::start(|request, _| match request.path.as_str() {
        "/repos/octo/app/commits/abc" => reply(
            200,
            r#"{"sha":"abc","commit":{"message":"m","verification":{"verified":true,"reason":"valid","signature":"-----BEGIN SSH SIGNATURE-----","payload":"tree"}}}"#,
        ),
        "/repos/octo/app/commits?sha=abc&per_page=100" => reply(
            200,
            r#"[{"sha":"abc","commit":{"verification":{"verified":true,"reason":"valid"}}},{"sha":"def","commit":{"verification":{"verified":false,"reason":"unsigned","signature":null}}}]"#,
        ),
        _ => reply(422, r#"{"message":"No commit found for SHA: missing"}"#),
    })
    .unwrap();
    let client = GitHubClient::new(server.endpoints(), "token".into());
    assert_eq!(
        client.commit_verification(&slug(), "abc").unwrap(),
        Some(CommitVerification {
            verified: true,
            reason: "valid".into(),
        })
    );
    assert_eq!(
        client.commit_verification(&slug(), "missing").unwrap(),
        None
    );
    let verifications = client.commit_verifications(&slug(), "abc").unwrap();
    assert_eq!(
        verifications,
        [
            (
                "abc".to_string(),
                CommitVerification {
                    verified: true,
                    reason: "valid".into(),
                }
            ),
            (
                "def".to_string(),
                CommitVerification {
                    verified: false,
                    reason: "unsigned".into(),
                }
            ),
        ]
    );
    assert!(
        client
            .commit_verifications(&slug(), "missing")
            .unwrap()
            .is_empty()
    );
}

/// Reads real data with `RYFT_GITHUB_TOKEN` (for example from `gh auth token`);
/// it never changes anything on GitHub.
#[test]
#[ignore]
fn live_read_only() {
    let token = std::env::var("RYFT_GITHUB_TOKEN").expect("set RYFT_GITHUB_TOKEN");
    let client = GitHubClient::new(Default::default(), token);
    let user = client.current_user().unwrap();
    println!("signed in as {} ({:?})", user.login, user.name);
    println!("primary email: {:?}", client.primary_email().unwrap());
    let repositories = client.repositories().unwrap();
    println!("{} repositories", repositories.len());
    for repository in repositories.iter().take(5) {
        println!("  {} private={}", repository.full_name, repository.private);
    }
    let slug = RepoSlug {
        owner: "rust-lang".into(),
        name: "log".into(),
    };
    let runs = client.workflow_runs(&slug).unwrap();
    println!("{} runs on {slug}", runs.len());
    if let Some(run) = runs.first() {
        println!(
            "  latest: {} #{} {:?}",
            run.workflow_name(),
            run.run_number,
            run.state()
        );
        let jobs = client.jobs(&slug, run.id).unwrap();
        println!(
            "  {} jobs; first has {} steps",
            jobs.len(),
            jobs.first().map_or(0, |job| job.steps.len())
        );
    }
    let pulls = client.pull_requests(&slug).unwrap();
    println!("{} open pull requests on {slug}", pulls.len());
}
