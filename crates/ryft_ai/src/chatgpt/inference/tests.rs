use std::io;

use ryft_github::test_support::{MockServer, reply};

use super::*;
use crate::DraftText;

const DELTA: &str = "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Hé\"}\r\n\r\n";
const COMPLETE: &str =
    "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_example\"}}\n\n";

#[test]
fn completion_survives_sse_and_utf8_split_across_reads() {
    struct Split<'a>(&'a [u8]);
    impl Read for Split<'_> {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            self.0.read(&mut buffer[..1])
        }
    }
    let input = format!(
        "{DELTA}data: {{\"type\":\"response.output_text.delta\",\ndata: \"delta\":\"llo\"}}\n\n{COMPLETE}"
    );
    let cancelled = AtomicBool::new(false);
    assert_eq!(
        stream(Split(input.as_bytes()), &cancelled).unwrap(),
        "Héllo"
    );
}

#[test]
fn cutoff_refusal_limits_and_cancellation_discard_partial_output() {
    let cancelled = AtomicBool::new(false);
    for (last, category) in [
        ("", ErrorCategory::Incomplete),
        (
            "data: {\"type\":\"response.refusal.delta\",\"delta\":\"no\"}\n\n",
            ErrorCategory::Incomplete,
        ),
        (
            "data: {\"type\":\"response.incomplete\"}\n\n",
            ErrorCategory::Incomplete,
        ),
        (
            "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"incomplete\"}}\n\n",
            ErrorCategory::InvalidResponse,
        ),
        (
            "data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"subscription_sharing_usage_limit_exceeded\"}}}\n\n",
            ErrorCategory::Limit,
        ),
    ] {
        let input = format!("{DELTA}{last}");
        assert_eq!(
            stream(input.as_bytes(), &cancelled).unwrap_err().category,
            category
        );
    }
    let large = json!({"type": "response.output_text.delta", "delta": "x".repeat(MAX_TEXT + 1)});
    assert_eq!(
        stream(format!("data: {large}\n\n").as_bytes(), &cancelled)
            .unwrap_err()
            .category,
        ErrorCategory::TooLarge
    );
    struct Cancel<'a>(&'a AtomicBool);
    impl Read for Cancel<'_> {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            self.0.store(true, std::sync::atomic::Ordering::Release);
            COMPLETE.as_bytes().read(buffer)
        }
    }
    assert_eq!(
        stream(Cancel(&cancelled), &cancelled).unwrap_err().category,
        ErrorCategory::Cancelled
    );
}

#[test]
fn read_timeouts_are_reported_as_timeouts() {
    struct Fail(Option<io::Error>);
    impl Read for Fail {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(self.0.take().unwrap())
        }
    }
    let cancelled = AtomicBool::new(false);
    for (error, category) in [
        (
            io::Error::other(ureq::Error::Timeout(ureq::Timeout::Global)),
            ErrorCategory::Timeout,
        ),
        (io::ErrorKind::TimedOut.into(), ErrorCategory::Timeout),
        (
            io::ErrorKind::ConnectionReset.into(),
            ErrorCategory::Incomplete,
        ),
    ] {
        assert_eq!(
            stream(Fail(Some(error)), &cancelled).unwrap_err().category,
            category
        );
    }
}

#[test]
fn final_message_wins_and_unread_events_may_change_shape() {
    let event = |value: serde_json::Value| format!("data: {value}\n\n");
    let message = |text: &str| json!({"type": "response.output_item.done", "item": {"type": "message", "content": [{"type": "output_text", "text": text}]}});
    let draft = r#"{"title":"Fix","body":""}"#;
    let input = [
        "data: [DONE]\n\n".to_owned(),
        event(json!({"type": "response.output_item.added", "delta": {"odd": true}, "code": 7})),
        event(
            json!({"type": "response.output_text.delta", "item_id": "msg_1", "delta": "Looking"}),
        ),
        event(message("Looking at the diff")),
        event(json!({"type": "response.output_text.delta", "item_id": "msg_2", "delta": "{"})),
        event(message(draft)),
        COMPLETE.to_owned(),
    ]
    .concat();
    let cancelled = AtomicBool::new(false);
    assert_eq!(stream(input.as_bytes(), &cancelled).unwrap(), draft);
    let blank = event(json!({"type": "response.output_text.delta", "delta": " "})) + COMPLETE;
    let error = stream(blank.as_bytes(), &cancelled).unwrap_err();
    assert_eq!(error.category, ErrorCategory::InvalidResponse);
    assert!(
        error.to_string().contains("completed without output text"),
        "{error}"
    );
    assert_eq!(error.diagnostics.check, Some("no_output_text"));
    assert_eq!(
        error.diagnostics.event_types,
        ["response_output_text_delta", "response_completed"]
    );
    assert_eq!(error.diagnostics.events, 2);
}

#[test]
fn uses_bearer_and_stateless_responses_without_hidden_models() {
    let draft = r#"{"title":"Fix the example","body":""}"#;
    let server = MockServer::start(move |request, _| match request.path.as_str() {
        "/v1/models" => reply(200, r#"{"models":[{"visibility":"hidden","slug":"hidden","display_name":"Hidden"},{"visibility":"list","slug":"model","display_name":"Model"}]}"#),
        // The ChatGPT plan route streams without a content type.
        "/v1/responses" => {
            let delta = json!({"type": "response.output_text.delta", "delta": draft});
            reply(200, &format!("data: {delta}\n\n{COMPLETE}"))
        }
        _ => reply(404, ""),
    }).unwrap();
    let client = Client::for_loopback(server.base().trim_start_matches("http://").parse().unwrap());
    let cancelled = AtomicBool::new(false);
    let account = Account::for_test();
    assert!(account.permits_inference());
    let catalog = models(&client, &account, &cancelled).unwrap();
    assert_eq!(
        catalog,
        [Model {
            id: "model".into(),
            display_name: "Model".into()
        }]
    );
    let connection = client
        .chatgpt_connection(&account, catalog[0].id.clone())
        .unwrap();
    let text =
        crate::generate(&connection, DraftKind::CommitMessage, "sample", &cancelled).unwrap();
    assert_eq!(DraftText::parse(&text).unwrap().title, "Fix the example");
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[1].method, "POST");
    assert_eq!(requests[1].headers["accept"], "text/event-stream");
    assert!(
        requests
            .iter()
            .all(|request| request.headers["authorization"] == "Bearer test-token")
    );
    let body: serde_json::Value = serde_json::from_str(&requests[1].body).unwrap();
    assert_eq!(body["model"], "model");
    assert_eq!(
        body["instructions"],
        DraftKind::CommitMessage.instructions()
    );
    assert_eq!(body["input"], json!([{"role":"user","content":"sample"}]));
    assert_eq!(body["store"], false);
    assert_eq!(body["stream"], true);
    for prohibited in ["max_output_tokens", "conversation", "tools"] {
        assert!(body.get(prohibited).is_none());
    }
}

#[test]
fn a_declared_non_stream_content_type_is_rejected() {
    let server = MockServer::start(|_, _| {
        let mut response = reply(200, r#"{"output":[]}"#);
        response.headers = vec![("content-type".into(), "application/json".into())];
        response
    })
    .unwrap();
    let client = Client::for_loopback(server.base().trim_start_matches("http://").parse().unwrap());
    let connection = client
        .chatgpt_connection(&Account::for_test(), "model".into())
        .unwrap();
    let error = crate::generate(
        &connection,
        DraftKind::CommitMessage,
        "sample",
        &AtomicBool::new(false),
    )
    .unwrap_err();
    assert_eq!(error.category, ErrorCategory::InvalidResponse);
    assert!(
        error.to_string().contains("content type application/json"),
        "{error}"
    );
    assert_eq!(error.diagnostics.check, Some("content_type"));
    assert_eq!(error.diagnostics.content_type, Some("json"));
    assert_eq!(error.diagnostics.bytes, 13);
    assert_eq!(error.reply.as_ref().unwrap().as_str(), r#"{"output":[]}"#);
    // The raw reply can contain the user's code; only error reports show it.
    assert!(!format!("{error} {error:?}").contains("output"));
}

#[test]
fn bounded_json_requires_the_entire_response_to_fit() {
    let catalog = r#"{"models":[]}"#;
    let response_with_trailing_bytes = format!("{catalog} ");
    let server = MockServer::start(move |request, _| {
        if request.path == "/fit" {
            reply(200, catalog)
        } else {
            reply(200, &response_with_trailing_bytes)
        }
    })
    .unwrap();
    let client = Client::for_loopback(server.base().trim_start_matches("http://").parse().unwrap());
    let cancelled = AtomicBool::new(false);
    let load = |path| {
        let mut response = client.agent.get(client.api_url(path)).call().unwrap();
        read_json_with_limit::<Catalog>(response.body_mut(), &cancelled, catalog.len() as u64)
    };
    assert!(load("/fit").unwrap().models.is_empty());
    assert!(matches!(
        load("/over"),
        Err(error) if error.category == ErrorCategory::TooLarge
    ));
}
