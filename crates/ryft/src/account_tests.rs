use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, TestAppContext,
    test::{TestAppContextExt as _, TestWindowExt as _},
};
use ryft_config::RyftAccount;
use ryft_git::test_support::TestRepo;
use ryft_github::test_support::{MockServer, Recorded, Reply, reply};

use crate::{
    account::{self, token_key},
    github_tests::{click_when_present, requested},
    workspace::{
        AppServices,
        tests::{init_test_app, open_workspace},
    },
};

const TIMEOUT: Duration = Duration::from_secs(30);
const DAY: i64 = 24 * 60 * 60;
const ACCOUNT_JSON: &str = r#"{"id":7,"name":"Octo Cat","github_username":"octo","avatar_url":null,"email":"octo@example.com"}"#;

fn start_server(route: impl Fn(&Recorded, &str) -> Reply + Send + Sync + 'static) -> MockServer {
    MockServer::start(route).unwrap()
}

/// Points Ryft at `server` and signs this computer in as `verified_days_ago`
/// days since the website last confirmed it, or signs it out with `None`.
fn set_up_account(server: &MockServer, verified_days_ago: Option<i64>, cx: &mut App) {
    cx.global_mut::<AppServices>().account.base_url = server.base().to_string();
    let Some(days) = verified_days_ago else {
        AppServices::update_state(cx, |state| state.ryft_account = None);
        return;
    };
    AppServices::global(cx)
        .secrets
        .set(&token_key(), "ryft-token")
        .unwrap();
    AppServices::update_state(cx, |state| {
        state.ryft_account = Some(RyftAccount {
            id: 7,
            name: "Octo Cat".into(),
            login: "octo".into(),
            avatar_url: None,
            verified_at: chrono::Utc::now().timestamp() - days * DAY,
        });
    });
}

fn repository() -> TestRepo {
    let repo = TestRepo::new().unwrap();
    repo.write("a.txt", "one\n").unwrap();
    repo.commit_all("Initial").unwrap();
    repo
}

fn saved_token(cx: &App) -> Option<String> {
    AppServices::global(cx).secrets.get(&token_key()).unwrap()
}

fn shows(handle: AnyWindowHandle, id: &'static str, cx: &mut TestAppContext) -> bool {
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.try_find(id).is_some()
    })
    .unwrap()
}

#[gpui_kit::test]
async fn device_sign_in_unlocks_the_workspace(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let config_dir = tempfile::tempdir().unwrap();
    cx.update(|cx| init_test_app(config_dir.path(), cx));
    let polls = AtomicUsize::new(0);
    let server = start_server(move |request, base| {
        match (request.method.as_str(), request.path.as_str()) {
            ("POST", "/api/app/device/code") => reply(
                200,
                &format!(
                    r#"{{"device_code":"device-1","user_code":"BCDF-GHJK","verification_uri":"{base}/activate","verification_uri_complete":"{base}/activate?code=BCDF-GHJK","expires_in":900,"interval":1}}"#
                ),
            ),
            ("POST", "/api/app/device/token") if polls.fetch_add(1, Ordering::SeqCst) == 0 => {
                reply(400, r#"{"error":"authorization_pending"}"#)
            }
            ("POST", "/api/app/device/token") => reply(
                200,
                r#"{"access_token":"ryft-token","token_type":"bearer"}"#,
            ),
            ("GET", "/api/app/account") => reply(200, ACCOUNT_JSON),
            _ => reply(404, r#"{"message":"Not Found"}"#),
        }
    });
    let base = server.base().to_string();
    cx.update(|cx| set_up_account(&server, None, cx));

    let repo = repository();
    let (handle, _) = open_workspace(&repo, cx);
    click_when_present(handle, "sign-in-start".into(), cx).await;
    cx.wait_for(handle, TIMEOUT, |_, cx| {
        AppServices::global(cx).state.ryft_account.is_some()
    })
    .await;

    let (login, token) = cx.update(|cx| {
        let account = AppServices::global(cx).state.ryft_account.clone().unwrap();
        (account.login, saved_token(cx))
    });
    assert_eq!(login, "octo");
    assert_eq!(token.as_deref(), Some("ryft-token"));
    assert_eq!(
        cx.opened_url(),
        Some(format!("{base}/activate?code=BCDF-GHJK"))
    );
    let code_request = requested(&server, "POST", "/api/app/device/code").unwrap();
    assert!(code_request.body.contains("\"platform\""));
    cx.wait_for(handle, TIMEOUT, |window, _| {
        window.try_find("sign-in").is_none()
    })
    .await;
}

#[gpui_kit::test]
async fn uninvited_account_stays_locked(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let config_dir = tempfile::tempdir().unwrap();
    cx.update(|cx| init_test_app(config_dir.path(), cx));
    let server = start_server(|request, base| {
        match (request.method.as_str(), request.path.as_str()) {
            ("POST", "/api/app/device/code") => reply(
                200,
                &format!(
                    r#"{{"device_code":"device-1","user_code":"BCDF-GHJK","verification_uri":"{base}/activate","verification_uri_complete":"{base}/activate?code=BCDF-GHJK","expires_in":900,"interval":1}}"#
                ),
            ),
            ("POST", "/api/app/device/token") => reply(400, r#"{"error":"not_invited"}"#),
            _ => reply(404, r#"{"message":"Not Found"}"#),
        }
    });
    cx.update(|cx| set_up_account(&server, None, cx));

    let repo = repository();
    let (handle, _) = open_workspace(&repo, cx);
    click_when_present(handle, "sign-in-start".into(), cx).await;
    cx.wait_for(handle, TIMEOUT, |window, _| {
        window.try_find("sign-in-waitlist").is_some()
    })
    .await;

    let (account, token) = cx.update(|cx| {
        (
            AppServices::global(cx).state.ryft_account.clone(),
            saved_token(cx),
        )
    });
    assert_eq!(account, None);
    assert_eq!(token, None);
}

#[gpui_kit::test]
async fn revoked_access_locks_an_open_workspace(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let config_dir = tempfile::tempdir().unwrap();
    cx.update(|cx| init_test_app(config_dir.path(), cx));
    let server =
        start_server(
            |request, _| match (request.method.as_str(), request.path.as_str()) {
                ("GET", "/api/app/account") => {
                    reply(403, r#"{"message":"Your Ryft beta access has ended."}"#)
                }
                _ => reply(404, r#"{"message":"Not Found"}"#),
            },
        );
    cx.update(|cx| set_up_account(&server, Some(0), cx));

    let repo = repository();
    let (handle, _) = open_workspace(&repo, cx);
    cx.update(|cx| cx.global_mut::<AppServices>().main_window = Some(handle));
    assert!(!shows(handle, "sign-in", cx));

    cx.update(account::check).await;

    cx.wait_for(handle, TIMEOUT, |window, cx| {
        window.try_find("sign-in").is_some()
            && AppServices::global(cx).state.ryft_account.is_none()
            && saved_token(cx).is_none()
    })
    .await;
    let request = requested(&server, "GET", "/api/app/account").unwrap();
    assert_eq!(
        request.headers.get("authorization").map(String::as_str),
        Some("Bearer ryft-token")
    );
}

#[gpui_kit::test]
async fn offline_within_seven_days_keeps_working(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let config_dir = tempfile::tempdir().unwrap();
    cx.update(|cx| init_test_app(config_dir.path(), cx));
    let server = start_server(|_, _| reply(503, ""));
    cx.update(|cx| set_up_account(&server, Some(3), cx));

    let repo = repository();
    let (handle, _) = open_workspace(&repo, cx);
    cx.update(|cx| cx.global_mut::<AppServices>().main_window = Some(handle));

    cx.update(account::check).await;

    assert!(!shows(handle, "sign-in", cx));
    assert!(requested(&server, "GET", "/api/app/account").is_some());
    let account = cx.update(|cx| AppServices::global(cx).state.ryft_account.clone());
    assert_eq!(
        account.map(|account| account.login).as_deref(),
        Some("octo")
    );
}

#[gpui_kit::test]
async fn stale_account_must_reconnect(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let config_dir = tempfile::tempdir().unwrap();
    cx.update(|cx| init_test_app(config_dir.path(), cx));
    let online = Arc::new(AtomicBool::new(false));
    let route_online = online.clone();
    let server =
        start_server(
            move |request, _| match (request.method.as_str(), request.path.as_str()) {
                ("GET", "/api/app/account") if route_online.load(Ordering::SeqCst) => {
                    reply(200, ACCOUNT_JSON)
                }
                _ => reply(503, ""),
            },
        );
    cx.update(|cx| set_up_account(&server, Some(8), cx));

    let repo = repository();
    let (handle, _) = open_workspace(&repo, cx);
    cx.wait_for(handle, TIMEOUT, |window, _| {
        window.try_find("sign-in-retry").is_some()
    })
    .await;
    assert!(shows(handle, "sign-in-switch-account", cx));

    online.store(true, Ordering::SeqCst);
    cx.update_window(handle, |_, window, cx| window.click("sign-in-retry", cx))
        .unwrap();
    cx.wait_for(handle, TIMEOUT, |window, _| {
        window.try_find("sign-in").is_none()
    })
    .await;

    let verified_at = cx.update(|cx| {
        AppServices::global(cx)
            .state
            .ryft_account
            .as_ref()
            .unwrap()
            .verified_at
    });
    assert!(chrono::Utc::now().timestamp() - verified_at < 60);
}
