use std::sync::{Arc, atomic::AtomicBool};

use ryft_github::test_support::{MockServer, reply};
use serde_json::json;

use super::*;

fn client(server: &MockServer) -> Client {
    Client::for_loopback(server.base().trim_start_matches("http://").parse().unwrap())
}

#[test]
fn chatgpt_never_follows_redirects() {
    let destination = MockServer::start(|_, _| reply(200, "")).unwrap();
    let location = destination.base().to_owned();
    let redirect = MockServer::start(move |_, _| {
        let mut response = reply(307, "");
        response.headers.push(("location".into(), location.clone()));
        response
    })
    .unwrap();
    let connection = client(&redirect)
        .chatgpt_connection(&chatgpt::Account::for_test(), "model".into())
        .unwrap();
    assert!(
        generate(
            &connection,
            DraftKind::CommitMessage,
            "+example",
            &AtomicBool::new(false)
        )
        .is_err()
    );
    assert_eq!(redirect.requests().len(), 1);
    assert!(destination.requests().is_empty());
}

#[test]
fn cancellation_discards_an_arriving_response() {
    let cancelled = Arc::new(AtomicBool::new(false));
    let worker_cancelled = cancelled.clone();
    let server = MockServer::start(move |_, _| {
        worker_cancelled.store(true, Ordering::Release);
        let mut response = reply(
            200,
            concat!(
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"late text\"}\n\n",
                "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n",
            ),
        );
        response.headers = vec![("content-type".into(), "text/event-stream".into())];
        response
    })
    .unwrap();
    let connection = client(&server)
        .chatgpt_connection(&chatgpt::Account::for_test(), "model".into())
        .unwrap();
    assert_eq!(
        generate(
            &connection,
            DraftKind::CommitMessage,
            "+example",
            &cancelled
        )
        .unwrap_err()
        .category,
        ErrorCategory::Cancelled
    );
    assert_eq!(
        generate(&connection, DraftKind::CommitMessage, "+second", &cancelled)
            .unwrap_err()
            .category,
        ErrorCategory::Cancelled
    );
    assert_eq!(server.requests().len(), 1);
}

#[test]
fn generation_requires_an_event_stream_and_a_completed_event() {
    for (mime, category) in [
        ("application/json", ErrorCategory::InvalidResponse),
        ("text/event-stream", ErrorCategory::Incomplete),
    ] {
        let server = MockServer::start(move |_, _| {
            let mut response = reply(
                200,
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\n",
            );
            response.headers.push(("content-type".into(), mime.into()));
            response
        })
        .unwrap();
        let connection = client(&server)
            .chatgpt_connection(&chatgpt::Account::for_test(), "model".into())
            .unwrap();
        let error = generate(
            &connection,
            DraftKind::CommitMessage,
            "+example",
            &AtomicBool::new(false),
        )
        .unwrap_err();
        assert_eq!(error.category, category);
        assert_eq!(error.status, Some(200));
    }
}

#[test]
fn error_details_never_echo_the_response_message() {
    let server = MockServer::start(|_, _| {
        let mut response = reply(
            429,
            r#"{"error":{"code":"subscription_sharing_usage_limit_exceeded","message":"private"}}"#,
        );
        response
            .headers
            .push(("x-request-id".into(), "req_one".into()));
        response
    })
    .unwrap();
    let connection = client(&server)
        .chatgpt_connection(&chatgpt::Account::for_test(), "model".into())
        .unwrap();
    let error = generate(
        &connection,
        DraftKind::CommitMessage,
        "+example",
        &AtomicBool::new(false),
    )
    .unwrap_err();
    assert_eq!(error.category, ErrorCategory::Limit);
    assert_eq!(error.status, Some(429));
    assert_eq!(
        error.provider_code,
        Some("subscription_sharing_usage_limit_exceeded")
    );
    assert_eq!(error.request_id.as_deref(), Some("req_one"));
    assert!(!format!("{error} {error:?}").contains("private"));
    assert_eq!(server.requests().len(), 1);
}

#[test]
fn drafts_accept_only_the_expected_shape_and_safe_text() {
    let draft =
        DraftText::parse(r#"{"title":" Fix the example ","body":" Why\n\tMore "}"#).unwrap();
    assert_eq!(draft.title, "Fix the example");
    assert_eq!(draft.body, "Why\n\tMore");
    for text in [
        r#"{"title":"Fix","body":"","author":"Ada"}"#.into(),
        r#"{"title":"Fix\n","body":""}"#.into(),
        r#"{"title":"Fix","body":"\u0000"}"#.into(),
        r#"{"title":"Fix"}"#.into(),
        json!({"title":"a".repeat(121),"body":""}).to_string(),
        json!({"title":"Fix","body":"é".repeat(2049)}).to_string(),
    ] {
        assert_eq!(
            DraftText::parse(&text).unwrap_err().category,
            ErrorCategory::InvalidDraft
        );
    }
}

#[test]
#[ignore = "requires explicit opt-in and a real ChatGPT test account"]
fn ai_live_connect_and_generate() {
    const FIXTURE: &str = "diff --git a/example.txt b/example.txt\n--- a/example.txt\n+++ b/example.txt\n@@ -1 +1 @@\n-old message\n+new message\n";
    assert!(
        matches!(
            std::env::var("RYFT_AI_LIVE_PROVIDER").as_deref(),
            Ok("chatgpt-plan")
        ),
        "Set RYFT_AI_LIVE_PROVIDER=chatgpt-plan to opt in"
    );
    let client = Client::default();
    let cancelled = AtomicBool::new(false);
    let host_id = format!("urn:uuid:{}", uuid::Uuid::new_v4());
    let login = chatgpt::SignIn::start(&host_id, None, false).expect("Prepare login");
    println!(
        "Open the sign-in URL in your browser once:\n{}",
        login.authorization_url()
    );
    let account = login.finish(&client, &cancelled).expect("ChatGPT sign-in");
    let result = (|| {
        let catalog = chatgpt::models(&client, &account, &cancelled)?;
        let model = catalog
            .into_iter()
            .next()
            .ok_or(ErrorCategory::InvalidResponse)?;
        let connection = client.chatgpt_connection(&account, model.id)?;
        let text = generate(&connection, DraftKind::CommitMessage, FIXTURE, &cancelled)?;
        DraftText::parse(&text)
    })();
    chatgpt::revoke(&client, &account).expect("ChatGPT remote revocation");
    result.expect("ChatGPT generation and draft validation");
}
