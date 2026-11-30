use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Sizable as _, StyledExt as _,
    button::{Button, ButtonVariants as _},
    h_flex, v_flex,
};
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement as _,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _,
    TestSupportExt as _, WeakEntity, Window, div, prelude::FluentBuilder as _, px,
};
use ryft_ai::{DraftKind, DraftText};
use ryft_git::{StagedAiStamp, staged_ai_evidence, staged_ai_stamp};

use crate::{
    ResultExt as _,
    ai_requests::{self, Provider},
    detail_panel::DetailPanel,
};

const STALE: &str = "Staged changes changed. Generate a new message.";
const CHANGED_CONTEXT: &str =
    "The active repository or ChatGPT connection changed. Generate again.";

type FormFields = (SharedString, SharedString);
type SkippedFiles = (usize, SharedString);

pub(crate) struct CommitContext {
    pub(crate) workdir: PathBuf,
    pub(crate) profile_id: String,
    pub(crate) provider: Provider,
    pub(crate) fields: FormFields,
}

impl CommitContext {
    fn matches(&self, other: &Self) -> bool {
        self.workdir == other.workdir
            && self.profile_id == other.profile_id
            && self.provider == other.provider
    }
}

struct Suggestion {
    context: CommitContext,
    stamp: StagedAiStamp,
    draft: DraftText,
}

#[derive(Default)]
pub(crate) struct DraftAction {
    request: Option<Arc<AtomicBool>>,
    suggestion: Option<Arc<Suggestion>>,
    error: Option<SharedString>,
    error_info: Option<ai_requests::ErrorInfo>,
    skipped: Option<SkippedFiles>,
    show_skipped: bool,
}

impl DraftAction {
    fn cancel(&mut self) {
        if let Some(request) = self.request.take() {
            request.store(true, Ordering::Release);
        }
    }

    fn start(&mut self, request: Arc<AtomicBool>) {
        self.request = Some(request);
        self.error = None;
        self.error_info = None;
        self.skipped = None;
        self.show_skipped = false;
        self.suggestion = None;
    }
}

impl Drop for DraftAction {
    fn drop(&mut self) {
        self.cancel();
    }
}

pub(crate) fn action(
    state: &Entity<DraftAction>,
    can_generate: bool,
    compose: Option<Button>,
    cx: &Context<DetailPanel>,
) -> Option<AnyElement> {
    if !Provider::configured(cx) {
        return None;
    }
    let draft = state.read(cx);
    let pending = draft.request.is_some();
    let paused =
        Provider::active(cx).is_some_and(|provider| ai_requests::plan_paused(&provider, cx));
    let click = state.clone();
    let generate_button = Button::new("ai-generate-commit-message")
        .outline()
        .small()
        .label(if pending {
            "Cancel Generation"
        } else if paused {
            "Try Again"
        } else {
            "Generate Commit Message"
        })
        .tooltip(if pending {
            "Stop waiting for the draft. ChatGPT may still count this request."
        } else {
            "Uses your staged changes and ChatGPT plan. Does not create a commit."
        })
        .disabled(!pending && !can_generate)
        .on_click(cx.listener(move |panel, _, window, cx| {
            if click.read(cx).request.is_some() {
                click.update(cx, |draft, cx| {
                    draft.cancel();
                    cx.notify();
                });
            } else if let Some(context) = panel.draft_context(cx) {
                generate(context, cx.entity().downgrade(), &click, window, cx);
            }
        }));
    let mut controls = v_flex().gap_1().child(
        h_flex()
            .flex_wrap()
            .gap_2()
            .child(generate_button)
            .children(compose),
    );
    if pending {
        controls = controls.child(
            div()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child("Writing a commit message…"),
        );
    }
    if let Some(error) = &draft.error {
        controls = controls.child(
            h_flex()
                .gap_1()
                .items_start()
                .child(
                    div()
                        .id("ai-draft-error")
                        .flex_1()
                        .text_xs()
                        .text_color(cx.theme().danger)
                        .child(error.clone())
                        .test_support(),
                )
                .when_some(draft.error_info.clone(), |row, info| {
                    row.child(ai_requests::error_actions("ai-draft", info))
                }),
        );
    }
    if let Some((count, skipped)) = &draft.skipped {
        let toggle = state.clone();
        controls = controls.child(
            h_flex()
                .flex_wrap()
                .gap_1()
                .child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(if *count == 1 {
                            "1 staged file skipped".to_owned()
                        } else {
                            format!("{count} staged files skipped")
                        }),
                )
                .child(
                    Button::new("ai-commit-skipped-details")
                        .xsmall()
                        .ghost()
                        .label(if draft.show_skipped {
                            "Hide Details"
                        } else {
                            "Show Details"
                        })
                        .on_click(move |_, _, cx| {
                            toggle.update(cx, |draft, cx| {
                                draft.show_skipped = !draft.show_skipped;
                                cx.notify();
                            });
                        }),
                ),
        );
        if draft.show_skipped {
            controls = controls.child(
                div()
                    .id("ai-commit-skipped")
                    .max_h(px(72.))
                    .overflow_y_scroll()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(skipped.clone())
                    .test_support(),
            );
        }
    }
    if let Some(suggestion) = &draft.suggestion {
        let apply = state.clone();
        let discard = state.clone();
        let suggestion = suggestion.clone();
        controls = controls.child(
            v_flex()
                .id("ai-commit-suggestion")
                .gap_1()
                .child(
                    div()
                        .text_xs()
                        .child("Draft ready. Your message hasn’t changed."),
                )
                .child(
                    div()
                        .text_sm()
                        .font_semibold()
                        .child(suggestion.draft.title.clone()),
                )
                .when(!suggestion.draft.body.is_empty(), |body| {
                    body.child(
                        div()
                            .id("ai-commit-suggestion-body")
                            .max_h(px(96.))
                            .overflow_y_scroll()
                            .text_xs()
                            .child(suggestion.draft.body.clone()),
                    )
                })
                .child(
                    h_flex()
                        .gap_2()
                        .child(
                            Button::new("ai-commit-replace")
                                .small()
                                .outline()
                                .label("Replace Message")
                                .on_click(cx.listener(move |panel, _, window, cx| {
                                    if let Some(now) = panel
                                        .draft_context(cx)
                                        .filter(|now| suggestion.context.matches(now))
                                    {
                                        check_and_apply(
                                            suggestion.clone(),
                                            now.fields,
                                            cx.entity().downgrade(),
                                            apply.clone(),
                                            window,
                                            cx,
                                        );
                                    } else {
                                        apply.update(cx, |draft, cx| {
                                            draft.suggestion = None;
                                            draft.error = Some(CHANGED_CONTEXT.into());
                                            draft.error_info = None;
                                            cx.notify();
                                        });
                                    }
                                })),
                        )
                        .child(
                            Button::new("ai-commit-discard")
                                .small()
                                .ghost()
                                .label("Discard Draft")
                                .on_click(move |_, _, cx| {
                                    discard.update(cx, |draft, cx| {
                                        draft.suggestion = None;
                                        draft.skipped = None;
                                        cx.notify();
                                    });
                                    ai_requests::draft_resolved(
                                        DraftKind::CommitMessage,
                                        false,
                                        cx,
                                    );
                                }),
                        ),
                )
                .test_support(),
        );
    }
    Some(controls.into_any_element())
}

fn generate(
    context: CommitContext,
    panel: WeakEntity<DetailPanel>,
    state: &Entity<DraftAction>,
    window: &mut Window,
    cx: &mut App,
) {
    let token = Arc::new(AtomicBool::new(false));
    state.update(cx, |draft, cx| {
        draft.start(token.clone());
        cx.notify();
    });
    let workdir = context.workdir.clone();
    let evidence = cx.background_spawn(async move {
        let evidence = staged_ai_evidence(&workdir)
            .map_err(|_| "Could not read staged changes for a commit message.")?;
        let mut prompt = String::new();
        let skipped = if evidence.changes.omitted.is_empty() {
            None
        } else {
            prompt.push_str("This is a selection of the staged changes, not the full diff.\n\n");
            let count = evidence.changes.omitted.len();
            let mut notice = String::new();
            for (path, reason) in evidence.changes.omitted {
                use std::fmt::Write as _;
                writeln!(notice, "{path} ({reason})")
                    .map_err(|_| "Could not list skipped files.")?;
            }
            Some((count, SharedString::from(notice)))
        };
        if evidence.changes.patches.is_empty() {
            return Ok((evidence.stamp, None, skipped));
        }
        for patch in evidence.changes.patches {
            prompt.push_str(&patch.text);
        }
        Ok::<_, &'static str>((evidence.stamp, Some(SharedString::from(prompt)), skipped))
    });
    let state = state.downgrade();
    let handle = window.window_handle();
    cx.spawn(async move |cx| {
        let evidence = evidence.await;
        if token.load(Ordering::Acquire) {
            cx.update(|cx| release(&state, &token, cx));
            return;
        }
        let (stamp, prompt, skipped) = match evidence {
            Ok(evidence) => evidence,
            Err(error) => {
                cx.update(|cx| stop(&state, &token, error.into(), None, cx));
                return;
            }
        };
        let Some(prompt) = prompt else {
            cx.update(|cx| {
                stop(
                    &state,
                    &token,
                    "Stage text changes to generate a commit message.".into(),
                    skipped,
                    cx,
                )
            });
            return;
        };
        let request = cx.update(|cx| {
            if !panel
                .upgrade()
                .and_then(|panel| panel.read(cx).draft_context(cx))
                .is_some_and(|now| context.matches(&now))
            {
                return Err(CHANGED_CONTEXT);
            }
            ai_requests::generate(
                &context.workdir,
                &context.profile_id,
                &context.provider,
                DraftKind::CommitMessage,
                prompt,
                token.clone(),
                DraftText::parse,
                cx,
            )
        });
        let task = match request {
            Ok(task) => task,
            Err(error) => {
                cx.update(|cx| stop(&state, &token, error.into(), None, cx));
                return;
            }
        };
        let result = task.await;
        if token.load(Ordering::Acquire) {
            cx.update(|cx| release(&state, &token, cx));
            return;
        }
        let draft = match result {
            Ok(draft) => draft,
            Err(failure) => {
                let info = context
                    .provider
                    .failure_info(DraftKind::CommitMessage, &failure);
                let message = ai_requests::draft_failure(failure.into_error());
                cx.update(|cx| finish(&state, &token, message, Some(info), None, cx));
                return;
            }
        };
        let workdir = context.workdir.clone();
        let fresh = cx
            .update(|cx| {
                cx.background_spawn(async move {
                    staged_ai_stamp(&workdir).is_ok_and(|current| current == stamp)
                })
            })
            .await;
        if token.load(Ordering::Acquire) {
            cx.update(|cx| release(&state, &token, cx));
            return;
        }
        let suggestion = Arc::new(Suggestion {
            context,
            stamp,
            draft,
        });
        handle
            .update(cx, |_, window, cx| {
                let current = panel
                    .upgrade()
                    .and_then(|panel| panel.read(cx).draft_context(cx).map(|now| (panel, now)))
                    .filter(|(_, now)| suggestion.context.matches(now));
                let Some((panel, now)) = current else {
                    stop(&state, &token, CHANGED_CONTEXT.into(), None, cx);
                    return;
                };
                let Some(ready) = state.upgrade() else {
                    return;
                };
                if !fresh {
                    stop(&state, &token, STALE.into(), None, cx);
                    return;
                }
                let fill = now.fields == suggestion.context.fields
                    && now.fields.0.is_empty()
                    && now.fields.1.is_empty();
                ready.update(cx, |draft, cx| {
                    draft.request = None;
                    draft.skipped = skipped;
                    if !fill {
                        draft.suggestion = Some(suggestion.clone());
                    }
                    cx.notify();
                });
                if fill {
                    panel.update(cx, |panel, cx| {
                        panel.apply_commit_draft(&suggestion.draft, window, cx)
                    });
                    ai_requests::draft_resolved(DraftKind::CommitMessage, true, cx);
                }
            })
            .log_err();
    })
    .detach();
}

fn stop(
    state: &WeakEntity<DraftAction>,
    token: &Arc<AtomicBool>,
    message: SharedString,
    skipped: Option<SkippedFiles>,
    cx: &mut App,
) {
    finish(state, token, message, None, skipped, cx);
}

fn finish(
    state: &WeakEntity<DraftAction>,
    token: &Arc<AtomicBool>,
    message: SharedString,
    info: Option<ai_requests::ErrorInfo>,
    skipped: Option<SkippedFiles>,
    cx: &mut App,
) {
    let Some(state) = state.upgrade() else {
        return;
    };
    state.update(cx, |draft, cx| {
        if draft
            .request
            .as_ref()
            .is_some_and(|active| Arc::ptr_eq(active, token))
        {
            draft.request = None;
            draft.error = Some(message);
            draft.error_info = info;
            draft.skipped = skipped;
            cx.notify();
        }
    });
}

/// Ends a request cancelled from elsewhere, such as turning AI drafts off or
/// switching profiles, so Generate works again. Cancel Generation has
/// already ended its own request, and a newer request keeps running.
fn release(state: &WeakEntity<DraftAction>, token: &Arc<AtomicBool>, cx: &mut App) {
    let Some(state) = state.upgrade() else {
        return;
    };
    state.update(cx, |draft, cx| {
        if draft
            .request
            .as_ref()
            .is_some_and(|active| Arc::ptr_eq(active, token))
        {
            draft.request = None;
            cx.notify();
        }
    });
}

fn check_and_apply(
    suggestion: Arc<Suggestion>,
    fields: FormFields,
    panel: WeakEntity<DetailPanel>,
    state: Entity<DraftAction>,
    window: &mut Window,
    cx: &mut App,
) {
    let workdir = suggestion.context.workdir.clone();
    let stamp = suggestion.stamp;
    let fresh = cx.background_spawn(async move {
        staged_ai_stamp(&workdir).is_ok_and(|current| current == stamp)
    });
    let handle = window.window_handle();
    cx.spawn(async move |cx| {
        let fresh = fresh.await;
        handle
            .update(cx, |_, window, cx| {
                if !state
                    .read(cx)
                    .suggestion
                    .as_ref()
                    .is_some_and(|active| Arc::ptr_eq(active, &suggestion))
                {
                    return;
                }
                let Some(panel) = panel.upgrade() else {
                    return;
                };
                let now = panel.read(cx).draft_context(cx);
                let error = if !fresh {
                    Some(STALE)
                } else if now
                    .as_ref()
                    .is_none_or(|now| !suggestion.context.matches(now))
                {
                    Some(CHANGED_CONTEXT)
                } else if now.is_some_and(|now| now.fields != fields) {
                    Some("The commit message changed. Review the draft before replacing it.")
                } else {
                    None
                };
                state.update(cx, |draft, cx| {
                    draft.error = error.map(Into::into);
                    draft.error_info = None;
                    if error.is_none() || matches!(error, Some(STALE | CHANGED_CONTEXT)) {
                        draft.suggestion = None;
                    }
                    cx.notify();
                });
                if error.is_none() {
                    panel.update(cx, |panel, cx| {
                        panel.apply_commit_draft(&suggestion.draft, window, cx)
                    });
                    ai_requests::draft_resolved(DraftKind::CommitMessage, true, cx);
                }
            })
            .log_err();
    })
    .detach();
}

#[cfg(test)]
pub(crate) mod tests {
    use std::{ffi::OsStr, time::Duration};

    use gpui_kit::{
        TestAppContext,
        test::{TestAppContextExt as _, TestWindowExt as _},
    };
    use ryft_config::SecretKey;
    use ryft_git::test_support::TestRepo;
    use ryft_github::test_support::{MockServer, Recorded, Reply, reply};
    use serde_json::{Value, json};
    use uuid::Uuid;

    use super::*;
    use crate::{
        github_tests::click_when_present,
        workspace::{
            AppServices,
            tests::{init_test_app, open_workspace},
        },
    };

    pub(crate) fn mock_chatgpt(cx: &mut App, draft: Value) -> MockServer {
        mock_chatgpt_before_response(cx, draft, || {})
    }

    fn mock_chatgpt_before_response(
        cx: &mut App,
        draft: Value,
        before_response: impl Fn() + Send + Sync + 'static,
    ) -> MockServer {
        let delta = json!({"type": "response.output_text.delta", "delta": draft.to_string()});
        let completed = json!({"type": "response.completed", "response": {"id": "resp_fixture"}});
        let events = format!(
            "event: response.output_text.delta\ndata: {delta}\n\nevent: response.completed\ndata: {completed}\n\n"
        );
        mock_chatgpt_reply(cx, move || {
            before_response();
            Reply {
                status: 200,
                headers: vec![("Content-Type".into(), "text/event-stream".into())],
                body: events.clone(),
            }
        })
    }

    pub(crate) fn mock_chatgpt_reply(
        cx: &mut App,
        respond: impl Fn() -> Reply + Send + Sync + 'static,
    ) -> MockServer {
        let server = MockServer::start(move |request, _| {
            if request.method == "POST" && request.path == "/v1/responses" {
                respond()
            } else {
                reply(404, "{}")
            }
        })
        .unwrap();
        let registration = Uuid::new_v4().to_string();
        let services = cx.global_mut::<AppServices>();
        let address = server
            .base()
            .strip_prefix("http://")
            .unwrap()
            .parse()
            .unwrap();
        services.chatgpt_client = ryft_ai::Client::for_loopback(address);
        let profile_id = services.active_profile().id.clone();
        services
            .ai_chatgpt_secrets
            .set(
                &SecretKey {
                    profile_id: profile_id.clone(),
                    host: "ai:openai".into(),
                    username: registration.clone(),
                },
                &serde_json::to_string(&ryft_ai::chatgpt::Account::for_test()).unwrap(),
            )
            .unwrap();
        AppServices::update_profiles(cx, |profiles, _| {
            let ai = &mut profiles
                .profiles
                .iter_mut()
                .find(|profile| profile.id == profile_id)
                .unwrap()
                .ai;
            ai.enabled = true;
            ai.chatgpt_model = Some("test-model".into());
            ai.chatgpt_registrations.push(registration.clone());
            ai.active_chatgpt_registration = Some(registration);
        });
        server
    }

    pub(crate) fn chatgpt_evidence(request: &Recorded) -> String {
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/v1/responses");
        assert_eq!(request.headers["authorization"], "Bearer test-token");
        let body: Value = serde_json::from_str(&request.body).unwrap();
        assert_eq!(body["model"], "test-model");
        assert_eq!(body["store"], false);
        assert_eq!(body["stream"], true);
        let input = body["input"].as_array().unwrap();
        assert_eq!(input.len(), 1);
        assert_eq!(input[0]["role"], "user");
        input[0]["content"].as_str().unwrap().to_owned()
    }

    #[gpui_kit::test]
    async fn ai_commit_message_failure_copies_details_without_changes(cx: &mut TestAppContext) {
        let config = tempfile::tempdir().unwrap();
        cx.executor().allow_parking();
        let server = cx.update(|cx| {
            cx.set_reduce_motion(true);
            init_test_app(config.path(), cx);
            mock_chatgpt_reply(cx, || Reply {
                status: 400,
                headers: vec![("x-request-id".into(), "req_fixture".into())],
                body: r#"{"error":{"code":"invalid_request_error"}}"#.into(),
            })
        });
        let repo = TestRepo::new().unwrap();
        let head = repo.commit_all("Initial").unwrap();
        repo.write("code.txt", "staged-marker\n").unwrap();
        repo.git(&["add", "--", "code.txt"]).unwrap();
        let (window, _) = open_workspace(&repo, cx);
        let timeout = Duration::from_secs(15);
        cx.wait_for(window, timeout, |window, _| {
            window
                .try_find("ai-generate-commit-message")
                .is_some_and(|button| button.disabled() != Some(true))
        })
        .await;
        click_when_present(window, "ai-generate-commit-message".into(), cx).await;
        click_when_present(window, "ai-draft-copy-error".into(), cx).await;
        let details = cx.read_from_clipboard().unwrap().text().unwrap();
        for expected in ["test-model", "rejected", "HTTP 400", "req_fixture"] {
            assert!(details.contains(expected), "{details}");
        }
        assert!(!details.contains("staged-marker"), "{details}");
        assert_eq!(server.requests().len(), 1);
        assert_eq!(repo.head().unwrap(), head);
    }

    #[gpui_kit::test]
    async fn ai_commit_message_failure_sends_the_reviewed_report_only_after_confirming(
        cx: &mut TestAppContext,
    ) {
        let config = tempfile::tempdir().unwrap();
        cx.executor().allow_parking();
        let reports = MockServer::start(|_, _| reply(202, r#"{"id":"stored"}"#)).unwrap();
        let reports_url = format!("{}/api/ai-reports", reports.base());
        let _chatgpt = cx.update(|cx| {
            cx.set_reduce_motion(true);
            init_test_app(config.path(), cx);
            cx.global_mut::<AppServices>().ai_report_url = reports_url;
            // The stream stops before response.completed.
            let delta = json!({"type": "response.output_text.delta", "delta": "reply-marker"});
            mock_chatgpt_reply(cx, move || reply(200, &format!("data: {delta}\n\n")))
        });
        let repo = TestRepo::new().unwrap();
        repo.commit_all("Initial").unwrap();
        repo.write("code.txt", "staged-marker\n").unwrap();
        repo.git(&["add", "--", "code.txt"]).unwrap();
        let (window, _) = open_workspace(&repo, cx);
        let timeout = Duration::from_secs(15);
        cx.wait_for(window, timeout, |window, _| {
            window
                .try_find("ai-generate-commit-message")
                .is_some_and(|button| button.disabled() != Some(true))
        })
        .await;
        click_when_present(window, "ai-generate-commit-message".into(), cx).await;
        click_when_present(window, "ai-draft-send-report".into(), cx).await;
        cx.wait_for(window, timeout, |window, _| {
            gpui_kit::base::test_support::texts(window)
                .iter()
                .any(|snapshot| snapshot.text().contains("reply-marker"))
        })
        .await;
        assert!(reports.requests().is_empty());

        click_when_present(window, "dialog-ok".into(), cx).await;
        cx.wait_for(window, timeout, |_, _| !reports.requests().is_empty())
            .await;
        let requests = reports.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "POST");
        assert_eq!(requests[0].path, "/api/ai-reports");
        let report: Value = serde_json::from_str(&requests[0].body).unwrap();
        assert_eq!(report["schema"], 1);
        assert_eq!(report["kind"], "commit_message");
        assert_eq!(report["model"], "test-model");
        assert_eq!(report["category"], "incomplete");
        assert_eq!(report["diagnostics"]["check"], "stream_ended");
        assert_eq!(
            report["diagnostics"]["event_types"],
            json!(["response_output_text_delta"])
        );
        assert!(
            report["response"]
                .as_str()
                .unwrap()
                .contains("reply-marker")
        );
        // The report holds ChatGPT's reply, never the changes Ryft sent.
        assert!(!requests[0].body.contains("staged-marker"));
    }

    #[gpui_kit::test]
    async fn ai_commit_message_fills_empty_form_on_one_click_and_checks_staging(
        cx: &mut TestAppContext,
    ) {
        let config = tempfile::tempdir().unwrap();
        let repo = TestRepo::new().unwrap();
        let workdir = repo.workdir().to_path_buf();
        let git = repo.git.clone();
        let git_context = repo.context();
        let first = AtomicBool::new(true);
        cx.executor().allow_parking();
        let server = cx.update(|cx| {
            cx.set_reduce_motion(true);
            init_test_app(config.path(), cx);
            let server = mock_chatgpt_before_response(
                cx,
                json!({"title": "Generated title", "body": "Generated reason"}),
                move || {
                    if first.swap(false, Ordering::AcqRel) {
                        std::fs::write(
                            workdir.join("new-staged.txt"),
                            "arrived after generation\n",
                        )
                        .unwrap();
                        git.run(
                            &workdir,
                            &["add", "--", "new-staged.txt"].map(OsStr::new),
                            &git_context,
                            ryft_git::RunOptions::default(),
                        )
                        .unwrap();
                    }
                },
            );
            AppServices::update_profiles(cx, |profiles, _| profiles.profiles[0].ai.enabled = false);
            server
        });
        repo.write("code.txt", "base\n").unwrap();
        let head = repo.commit_all("First").unwrap();
        repo.write("code.txt", "staged-marker\n").unwrap();
        repo.write(".ENV", "private-marker\n").unwrap();
        repo.write("huge.txt", &"x".repeat(ryft_git::AI_EVIDENCE_BYTES))
            .unwrap();
        repo.git(&["add", "--", "code.txt", ".ENV", "huge.txt"])
            .unwrap();
        repo.write("code.txt", "staged-marker\nworking-marker\n")
            .unwrap();
        let staged = repo.git(&["diff", "--cached"]).unwrap();
        let (window, _) = open_workspace(&repo, cx);
        let timeout = Duration::from_secs(20);
        cx.wait_for(window, timeout, |window, _| {
            window.try_find("commit-button").is_some()
        })
        .await;
        cx.update_window(window, |_, window, cx| {
            assert!(window.try_find("ai-generate-commit-message").is_none());
            AppServices::update_profiles(cx, |profiles, _| profiles.profiles[0].ai.enabled = true);
        })
        .unwrap();
        cx.wait_for(window, timeout, |window, _| {
            window
                .try_find("ai-generate-commit-message")
                .is_some_and(|button| button.disabled() != Some(true))
        })
        .await;
        assert!(server.requests().is_empty());
        cx.update_window(window, |_, window, cx| {
            window.click("ai-generate-commit-message", cx)
        })
        .unwrap();
        cx.wait_for(window, timeout, |window, _| {
            window.try_find("ai-draft-error").is_some()
        })
        .await;
        cx.update_window(window, |_, window, _| {
            assert!(window.try_find("ai-commit-skipped-details").is_none());
        })
        .unwrap();
        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        let evidence = chatgpt_evidence(&requests[0]);
        assert!(evidence.contains("+staged-marker") && evidence.contains("not the full diff"));
        for forbidden in ["working-marker", "private-marker", ".ENV", "huge.txt"] {
            assert!(!evidence.contains(forbidden));
        }
        assert_eq!(repo.head().unwrap(), head);
        repo.git(&["reset", "--", "new-staged.txt"]).unwrap();
        std::fs::remove_file(repo.workdir().join("new-staged.txt")).unwrap();
        cx.update_window(window, |_, window, cx| {
            window.click("ai-generate-commit-message", cx)
        })
        .unwrap();
        cx.wait_for(window, timeout, |window, _| {
            window
                .try_find("commit-button")
                .is_some_and(|button| button.disabled() != Some(true))
        })
        .await;
        cx.update_window(window, |_, window, cx| {
            assert!(window.try_find("ai-commit-skipped").is_none());
            window.click("ai-commit-skipped-details", cx);
        })
        .unwrap();
        cx.wait_for(window, timeout, |window, _| {
            window.try_find("ai-commit-skipped").is_some()
        })
        .await;
        cx.update_window(window, |_, window, cx| {
            window.click("ai-commit-skipped-details", cx);
        })
        .unwrap();
        assert_eq!(server.requests().len(), 2);
        assert_eq!(repo.head().unwrap(), head);
        assert_eq!(repo.git(&["diff", "--cached"]).unwrap(), staged);
        assert_eq!(
            repo.read("code.txt").unwrap(),
            "staged-marker\nworking-marker\n"
        );
        cx.update_window(window, |_, window, cx| {
            window.click("commit-summary", cx);
            window.press(
                if cfg!(target_os = "macos") {
                    "cmd-a"
                } else {
                    "ctrl-a"
                },
                cx,
            );
            window.input("Manual title", cx);
        })
        .unwrap();
        cx.update_window(window, |_, window, cx| {
            window.click("ai-generate-commit-message", cx)
        })
        .unwrap();
        cx.wait_for(window, timeout, |window, _| {
            window.try_find("ai-commit-suggestion").is_some()
        })
        .await;
        assert_eq!(server.requests().len(), 3);
        cx.update_window(window, |_, window, cx| {
            window.click("ai-commit-discard", cx)
        })
        .unwrap();
        cx.update_window(window, |_, window, cx| window.click("commit-button", cx))
            .unwrap();
        cx.wait_for(window, timeout, |_, _| {
            repo.head().is_ok_and(|current| current != head)
        })
        .await;
        assert_eq!(
            repo.git(&["log", "-1", "--format=%B"]).unwrap().trim(),
            "Manual title\n\nGenerated reason"
        );
    }
}
