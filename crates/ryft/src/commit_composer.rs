use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Sizable as _, StyledExt as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    dialog::{DialogAction, DialogClose, DialogFooter},
    h_flex,
    input::{Input, InputEvent, InputState, Textarea, TextareaState},
    v_flex,
};
use gpui_kit::{
    AnyElement, App, AppContext as _, Entity, InteractiveElement as _, IntoElement as _,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _, Subscription,
    TestSupportExt as _, Window, div, prelude::FluentBuilder as _, px,
};
use ryft_ai::DraftKind;
use ryft_git::{
    ComposeGroup, ComposeOutcome, ComposePlan, ComposeSnapshot, Operation, compose_snapshot,
};

use crate::{
    ai::CommitContext,
    ai_requests::{self, Provider},
    keyed_id,
    repository::{Repository, Selection, short_sha},
    workspace::AppServices,
};

struct Group {
    id: usize,
    title: Entity<InputState>,
    body: Entity<TextareaState>,
    units: Vec<u32>,
    _message_subscriptions: [Subscription; 2],
}

impl Group {
    fn new(
        id: usize,
        group: ComposeGroup,
        review: &Entity<Review>,
        window: &mut Window,
        cx: &mut App,
    ) -> Self {
        let title = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Summary")
                .default_value(group.title)
        });
        let body = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(2, 4)
                .placeholder("Description (optional)")
                .default_value(group.body)
        });
        let observe_message =
            |review: &gpui_kit::WeakEntity<Review>, event: &InputEvent, cx: &mut App| {
                if matches!(event, InputEvent::Change) {
                    let _ = review.update(cx, |_, cx| cx.notify());
                }
            };
        let review_for_title = review.downgrade();
        let review_for_body = review.downgrade();
        let message_subscriptions = [
            window.subscribe(&title, cx, move |_, event, _, cx| {
                observe_message(&review_for_title, event, cx);
            }),
            window.subscribe(&body, cx, move |_, event, _, cx| {
                observe_message(&review_for_body, event, cx);
            }),
        ];
        Self {
            id,
            title,
            body,
            units: group.unit_ids,
            _message_subscriptions: message_subscriptions,
        }
    }
}

#[derive(Default)]
struct Review {
    snapshot: Option<(Arc<ComposeSnapshot>, SharedString)>,
    groups: Vec<Group>,
    selected: Option<(usize, u32, SharedString)>,
    next_group: usize,
    show_details: bool,
    error: Option<SharedString>,
    error_info: Option<ai_requests::ErrorInfo>,
    pending: bool,
    /// The suggested groups were used or recorded as discarded.
    resolved: bool,
}

impl Review {
    fn plan(&self, cx: &App) -> Option<ComposePlan> {
        let (snapshot, _) = self.snapshot.as_ref()?;
        let plan = ComposePlan {
            snapshot: snapshot.clone(),
            groups: self
                .groups
                .iter()
                .map(|group| ComposeGroup {
                    title: group.title.read(cx).value().to_string(),
                    body: group.body.read(cx).value().to_string(),
                    unit_ids: group.units.clone(),
                })
                .collect(),
        };
        plan.validate().ok()?;
        Some(plan)
    }
}

const CHANGED: &str = "The repository or AI connection changed. Compose again.";

pub(crate) fn open(
    repository: Entity<Repository>,
    context: CommitContext,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(git) = AppServices::global(cx).git.clone() else {
        return;
    };
    let location = repository.read(cx).location().clone();
    let state = cx.new(|_| Review::default());
    let cancelled = Arc::new(AtomicBool::new(false));
    let work = cx.background_spawn(async move {
        let snapshot = Arc::new(compose_snapshot(&git, &location)?);
        let evidence = snapshot.evidence()?;
        Ok::<_, ryft_git::GitError>((snapshot, evidence))
    });
    let loaded = state.clone();
    cx.spawn(async move |cx| {
        let result = work.await;
        loaded.update(cx, |review, cx| {
            match result {
                Ok((snapshot, evidence)) => review.snapshot = Some((snapshot, evidence.into())),
                Err(error) => review.error = Some(error.to_string().into()),
            }
            cx.notify();
        });
    })
    .detach();
    let context = std::rc::Rc::new(context);
    window.open_dialog(cx, move |dialog, _, cx| {
        let review = state.read(cx);
        let ready = !review.groups.is_empty();
        let blocked = review.snapshot.is_none() && review.error.is_some();
        let mut body = v_flex().gap_3();
        if ready {
            body = body.child("Review the order, messages and staged units. Git hooks run in a temporary detached worktree without your unstaged files. Ryft will not push or run tests for you.")
                .child(v_flex().gap_3().max_h(px(510.)).id("ai-compose-groups").overflow_y_scroll()
                    .children(review.groups.iter().enumerate().map(|(index, group)| group_card(index, group, review, &state, cx))));
        } else if let Some((_, evidence)) = &review.snapshot {
            let toggle = state.clone();
            body = body
                .child(div().text_sm().child("Your staged changes will be shared with OpenAI."))
                .child(
                    h_flex().child(
                        Button::new("ai-compose-details")
                            .small()
                            .ghost()
                            .label(if review.show_details { "Hide Details" } else { "Show Details" })
                            .on_click(move |_, _, cx| {
                                toggle.update(cx, |review, cx| {
                                    review.show_details = !review.show_details;
                                    cx.notify();
                                });
                            }),
                    ),
                )
                .when(review.show_details, |body| {
                    body.child(div().text_xs().child(context.provider.billing()))
                        .child(div().text_xs().text_color(cx.theme().muted_foreground).child("Check for secrets. All staged changes must be included."))
                        .child(div().id("ai-compose-evidence").max_h(px(310.)).overflow_y_scroll().text_xs().child(evidence.clone()).test_support())
                });
        } else if review.error.is_none() {
            body = body.child("Reading staged changes…");
        }
        if review.pending {
            body = body.child("Planning commits… Large changes can take a few minutes.");
        }
        if let Some(error) = &review.error {
            body = body.child(
                h_flex()
                    .gap_2()
                    .items_start()
                    .child(
                        div()
                            .id("ai-compose-error")
                            .flex_1()
                            .text_sm()
                            .text_color(if blocked { cx.theme().foreground } else { cx.theme().danger })
                            .child(error.clone())
                            .test_support(),
                    )
                    .when_some(review.error_info.clone(), |row, info| {
                        row.child(ai_requests::error_actions("ai-compose", info))
                    }),
            );
        }
        let paused = ai_requests::plan_paused(&context.provider, cx);
        let label: SharedString = if ready { format!("Create {} Commits", review.groups.len()).into() }
            else if paused { "Try Again".into() } else { "Suggest Commits".into() };
        let valid_plan = ready && review.plan(cx).is_some();
        let disabled = if ready { !valid_plan } else { review.snapshot.is_none() || review.pending };
        if ready && !valid_plan {
            body = body.child(div().text_sm().text_color(cx.theme().warning)
                .child("Use two to eight groups, each with a valid commit message and at least one staged unit."));
        }
        let submit = state.clone();
        let context = context.clone();
        let close = cancelled.clone();
        let closed = state.clone();
        let cancel = cancelled.clone();
        let repository = repository.clone();
        dialog.title("Compose Commits").w(px(670.)).child(body)
            .footer(DialogFooter::new()
                .child(DialogClose::new().child(Button::new("dialog-cancel").outline().label(if blocked { "Close" } else { "Cancel" })))
                .when(!blocked, |footer| footer.child(DialogAction::new().child(Button::new("dialog-ok").primary().label(label).disabled(disabled)))))
            .on_ok(move |_, window, cx| {
                if !current(&repository, &context, cx) {
                    set_error(&submit, CHANGED, cx);
                    return false;
                }
                if !submit.read(cx).groups.is_empty() {
                    if let Some(plan) = submit.read(cx).plan(cx) {
                        submit.update(cx, |review, _| review.resolved = true);
                        ai_requests::draft_resolved(DraftKind::CommitPlan, true, cx);
                        repository.update(cx, |repository, cx| repository.run_operation(Operation::ComposeCommits(Arc::new(plan)), true, cx));
                        return true;
                    }
                } else {
                    generate(&submit, &context, cancel.clone(), window, cx);
                }
                false
            })
            .on_close(move |_, _, cx| {
                close.store(true, Ordering::Release);
                let discarded = closed.update(cx, |review, _| {
                    let discarded = !review.groups.is_empty() && !review.resolved;
                    review.resolved = true;
                    discarded
                });
                if discarded {
                    ai_requests::draft_resolved(DraftKind::CommitPlan, false, cx);
                }
            })
    });
}

fn current(repository: &Entity<Repository>, context: &CommitContext, cx: &App) -> bool {
    let services = AppServices::global(cx);
    services.active_profile().id == context.profile_id
        && Provider::active(cx).as_ref() == Some(&context.provider)
        && services
            .workspace
            .as_ref()
            .and_then(|workspace| workspace.upgrade())
            .is_some_and(|workspace| workspace.read(cx).repository() == Some(repository))
        && repository.read(cx).operation().is_none()
        && repository.read(cx).selection() == Some(Selection::Wip)
}

fn generate(
    state: &Entity<Review>,
    context: &CommitContext,
    cancelled: Arc<AtomicBool>,
    window: &mut Window,
    cx: &mut App,
) {
    let review = state.read(cx);
    if review.pending || cancelled.load(Ordering::Acquire) {
        return;
    }
    let Some((snapshot, evidence)) = review.snapshot.clone() else {
        return;
    };
    let worker = ai_requests::generate(
        &context.workdir,
        &context.profile_id,
        &context.provider,
        DraftKind::CommitPlan,
        evidence,
        cancelled.clone(),
        move |text: &str| ComposePlan::parse(snapshot, text),
        cx,
    );
    let worker = match worker {
        Ok(worker) => worker,
        Err(error) => {
            set_error(state, error, cx);
            return;
        }
    };
    state.update(cx, |review, cx| {
        review.pending = true;
        review.error = None;
        review.error_info = None;
        cx.notify();
    });
    let state = state.clone();
    let provider = context.provider.clone();
    let handle = window.window_handle();
    cx.spawn(async move |cx| {
        let result = worker.await.map_err(|failure| {
            let info = provider.failure_info(DraftKind::CommitPlan, &failure);
            let message = match failure {
                ai_requests::Failure::Provider(error) => ai_requests::draft_failure(error),
                ai_requests::Failure::Draft { error, .. } => error.to_string().into(),
            };
            (message, Some(info))
        });
        if cancelled.load(Ordering::Acquire) {
            // Cancelled from elsewhere, such as turning AI drafts off: this
            // dialog's request is spent, so only Close remains.
            state.update(cx, |review, cx| {
                review.pending = false;
                review.snapshot = None;
                review.error = Some(CHANGED.into());
                cx.notify();
            });
            return;
        }
        let updated = handle.update(cx, |_, window, cx| {
            let groups = match result {
                Ok(plan) => plan
                    .groups
                    .into_iter()
                    .enumerate()
                    .map(|(id, group)| Group::new(id, group, &state, window, cx))
                    .collect(),
                Err((error, details)) => {
                    set_failure(&state, error, details, cx);
                    return;
                }
            };
            state.update(cx, |review, cx| {
                review.pending = false;
                review.groups = groups;
                review.next_group = review.groups.len();
                cx.notify();
            });
        });
        if updated.is_err() {
            cancelled.store(true, Ordering::Release);
        }
    })
    .detach();
}

fn set_error(state: &Entity<Review>, error: impl Into<SharedString>, cx: &mut App) {
    set_failure(state, error.into(), None, cx);
}

fn set_failure(
    state: &Entity<Review>,
    error: SharedString,
    info: Option<ai_requests::ErrorInfo>,
    cx: &mut App,
) {
    state.update(cx, |review, cx| {
        review.pending = false;
        review.error = Some(error);
        review.error_info = info;
        cx.notify();
    });
}

fn group_card(
    index: usize,
    group: &Group,
    review: &Review,
    state: &Entity<Review>,
    cx: &App,
) -> AnyElement {
    let up = state.clone();
    let down = state.clone();
    let remove = state.clone();
    let preview = state.clone();
    let id = group.id;
    let total = review.groups.len();
    let mut card = v_flex()
        .gap_2()
        .p_2()
        .border_1()
        .border_color(cx.theme().border)
        .child(
            h_flex()
                .gap_2()
                .child(
                    div()
                        .flex_1()
                        .font_semibold()
                        .child(format!("Commit {}", index + 1)),
                )
                .child(
                    Button::new(keyed_id("ai-compose-up", id.to_string()))
                        .small()
                        .ghost()
                        .label("Up")
                        .disabled(index == 0)
                        .on_click(move |_, _, cx| reorder(&up, id, -1, cx)),
                )
                .child(
                    Button::new(keyed_id("ai-compose-down", id.to_string()))
                        .small()
                        .ghost()
                        .label("Down")
                        .disabled(index + 1 == total)
                        .on_click(move |_, _, cx| reorder(&down, id, 1, cx)),
                )
                .when(group.units.is_empty(), |row| {
                    row.child(
                        Button::new(keyed_id("ai-compose-remove", id.to_string()))
                            .small()
                            .ghost()
                            .label("Remove Empty Group")
                            .on_click(move |_, _, cx| {
                                remove.update(cx, |review, cx| {
                                    review
                                        .groups
                                        .retain(|group| group.id != id || !group.units.is_empty());
                                    cx.notify();
                                })
                            }),
                    )
                }),
        )
        .child(Input::new(&group.title).id(keyed_id("ai-compose-title", id.to_string())))
        .child(Textarea::new(&group.body));
    if let Some((snapshot, _)) = &review.snapshot {
        card = card.children(group.units.iter().filter_map(|unit| {
            let unit = snapshot.units().get(*unit as usize - 1)?;
            let unit_id = unit.id;
            let label = unit.hunk_index.map_or_else(
                || unit.path.clone(),
                |index| format!("{} · hunk {}", unit.path, index + 1),
            );
            let preview = preview.clone();
            Some(
                Button::new(keyed_id("ai-compose-unit", unit_id.to_string()))
                    .small()
                    .outline()
                    .label(label)
                    .on_click(move |_, _, cx| {
                        preview.update(cx, |review, cx| {
                            if review
                                .selected
                                .as_ref()
                                .is_some_and(|(_, selected, _)| *selected == unit_id)
                            {
                                review.selected = None;
                            } else if let Some(patch) = review
                                .snapshot
                                .as_ref()
                                .and_then(|(snapshot, _)| snapshot.unit_patch(unit_id))
                            {
                                review.selected = Some((id, unit_id, patch.into()));
                            }
                            cx.notify();
                        })
                    }),
            )
        }));
    }
    if let Some((owner, unit, patch)) = &review.selected
        && *owner == id
    {
        let unit = *unit;
        card = card
            .child(
                div()
                    .id("ai-compose-unit-preview")
                    .max_h(px(180.))
                    .overflow_y_scroll()
                    .text_xs()
                    .child(patch.clone())
                    .test_support(),
            )
            .child(
                h_flex()
                    .gap_1()
                    .flex_wrap()
                    .children(
                        review
                            .groups
                            .iter()
                            .enumerate()
                            .filter(|(_, group)| group.id != id)
                            .map(|(index, target)| {
                                let state = state.clone();
                                let target = target.id;
                                Button::new(keyed_id("ai-compose-move", target.to_string()))
                                    .small()
                                    .ghost()
                                    .label(format!("Move to {}", index + 1))
                                    .on_click(move |_, _, cx| {
                                        move_unit(&state, id, target, unit, cx)
                                    })
                            }),
                    )
                    .when(total < 8, |row| {
                        let state = state.clone();
                        row.child(
                            Button::new("ai-compose-move-new")
                                .small()
                                .ghost()
                                .label("Move to New Group")
                                .on_click(move |_, window, cx| {
                                    let next = state.read(cx).next_group;
                                    let group = Group::new(
                                        next,
                                        ComposeGroup {
                                            title: String::new(),
                                            body: String::new(),
                                            unit_ids: Vec::new(),
                                        },
                                        &state,
                                        window,
                                        cx,
                                    );
                                    state.update(cx, |review, cx| {
                                        review.next_group += 1;
                                        review.groups.push(group);
                                        cx.notify();
                                    });
                                    move_unit(&state, id, next, unit, cx);
                                }),
                        )
                    }),
            );
    }
    card.into_any_element()
}

fn reorder(state: &Entity<Review>, id: usize, offset: isize, cx: &mut App) {
    state.update(cx, |review, cx| {
        if let Some(index) = review.groups.iter().position(|group| group.id == id)
            && let Some(new) = index
                .checked_add_signed(offset)
                .filter(|new| *new < review.groups.len())
        {
            review.groups.swap(index, new);
            cx.notify();
        }
    });
}

fn move_unit(state: &Entity<Review>, from: usize, to: usize, unit: u32, cx: &mut App) {
    state.update(cx, |review, cx| {
        let Some(source) = review
            .groups
            .iter()
            .position(|group| group.id == from && group.units.contains(&unit))
        else {
            return;
        };
        let Some(target) = review
            .groups
            .iter()
            .position(|group| group.id == to && !group.units.contains(&unit))
        else {
            return;
        };
        review.groups[source].units.retain(|id| *id != unit);
        review.groups[target].units.push(unit);
        review.groups[target].units.sort_unstable();
        review.selected = None;
        cx.notify();
    });
}

pub(crate) fn show_outcome(outcome: Arc<ComposeOutcome>, window: &mut Window, cx: &mut App) {
    window.open_dialog(cx, move |dialog, _, cx| {
        dialog
            .title(format!("Created {} Commits", outcome.commits.len()))
            .w(px(520.))
            .child(
                v_flex()
                    .gap_3()
                    .id("ai-compose-result")
                    .max_h(px(360.))
                    .overflow_y_scroll()
                    .test_support()
                    .when_some(outcome.warning.clone(), |body, warning| {
                        body.child(
                            div()
                                .text_sm()
                                .text_color(cx.theme().warning)
                                .child(warning),
                        )
                    })
                    .children(outcome.commits.iter().map(|commit| {
                        v_flex()
                            .gap_1()
                            .child(div().text_xs().child(short_sha(commit.oid)))
                            .child(div().text_sm().child(commit.message.clone()))
                    })),
            )
    });
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use gpui_kit::{
        TestAppContext,
        test::{TestAppContextExt as _, TestWindowExt as _},
    };
    use ryft_git::test_support::TestRepo;
    use ryft_github::test_support::Reply;

    use super::*;
    use crate::{
        ai::tests::{chatgpt_evidence, mock_chatgpt, mock_chatgpt_reply},
        github_tests::click_when_present,
        workspace::tests::{init_test_app, open_workspace},
    };

    /// Whether the series was created. A failure notification fails the
    /// test with its text, which a timed-out wait would not show.
    fn composed(window: &Window) -> bool {
        if window.try_find("notification-details").is_some() {
            let texts = gpui_kit::base::test_support::texts(window);
            let texts: Vec<&str> = texts.iter().map(|text| text.text()).collect();
            panic!("Compose Commits failed: {texts:?}");
        }
        window.try_find("ai-compose-result").is_some()
    }

    #[gpui_kit::test]
    async fn ai_compose_commits_reviews_before_sending_and_publishes_only_on_create(
        cx: &mut TestAppContext,
    ) {
        let config = tempfile::tempdir().unwrap();
        let draft = serde_json::json!({
            "groups": [
                {"title": "First suggestion", "body": "", "unit_ids": [1]},
                {"title": "Second suggestion", "body": "", "unit_ids": [2]},
            ],
        });
        cx.executor().allow_parking();
        let server = cx.update(|cx| {
            cx.set_reduce_motion(true);
            init_test_app(config.path(), cx);
            mock_chatgpt(cx, draft)
        });
        let repo = TestRepo::new().unwrap();
        repo.git(&["config", "user.name", "Compose Test"]).unwrap();
        repo.git(&["config", "user.email", "compose-test@example.test"])
            .unwrap();
        repo.git(&["config", "commit.gpgsign", "false"]).unwrap();
        let base = repo.commit_all("Initial").unwrap();
        repo.write("app.txt", "staged application\n").unwrap();
        repo.write("test.txt", "staged regression test\n").unwrap();
        repo.git(&["add", "--", "app.txt", "test.txt"]).unwrap();
        repo.write("app.txt", "staged application\nprivate working token\n")
            .unwrap();
        let staged = repo.git(&["diff", "--cached"]).unwrap();
        let (window, _) = open_workspace(&repo, cx);
        let timeout = Duration::from_secs(20);
        cx.wait_for(window, timeout, |window, _| {
            window
                .try_find("ai-compose-commits")
                .is_some_and(|button| button.disabled() != Some(true))
        })
        .await;
        cx.update_window(window, |_, window, cx| {
            window.click("ai-compose-commits", cx)
        })
        .unwrap();
        cx.wait_for(window, timeout, |window, _| {
            window.try_find("ai-compose-details").is_some()
        })
        .await;
        cx.update_window(window, |_, window, cx| {
            assert!(window.try_find("ai-compose-evidence").is_none());
            window.click("ai-compose-details", cx);
        })
        .unwrap();
        cx.wait_for(window, timeout, |window, _| {
            window.try_find("ai-compose-evidence").is_some()
        })
        .await;
        cx.update_window(window, |_, window, cx| {
            window.click("ai-compose-details", cx);
        })
        .unwrap();
        cx.wait_for(window, timeout, |window, _| {
            window.try_find("ai-compose-evidence").is_none()
        })
        .await;
        assert!(server.requests().is_empty());
        cx.update_window(window, |_, window, cx| window.click("dialog-ok", cx))
            .unwrap();
        let unit = keyed_id("ai-compose-unit", "1");
        cx.wait_for(window, timeout, |window, _| {
            window.try_find(unit.clone()).is_some()
                && window
                    .try_find("dialog-ok")
                    .is_some_and(|button| button.disabled() != Some(true))
        })
        .await;
        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        let evidence = chatgpt_evidence(&requests[0]);
        assert!(evidence.contains("+staged application"));
        assert!(evidence.contains("+staged regression test"));
        assert!(!evidence.contains("private working token"));

        click_when_present(window, unit, cx).await;
        click_when_present(window, "ai-compose-move-new".into(), cx).await;
        let remove = keyed_id("ai-compose-remove", "0");
        cx.wait_for(window, timeout, |window, _| {
            window.try_find(remove.clone()).is_some()
                && window
                    .try_find("dialog-ok")
                    .is_some_and(|button| button.disabled() == Some(true))
        })
        .await;
        click_when_present(window, remove.clone(), cx).await;
        let title = keyed_id("ai-compose-title", "2");
        cx.wait_for(window, timeout, |window, _| {
            window.try_find(title.clone()).is_some()
                && window.try_find(remove.clone()).is_none()
                && window
                    .try_find("dialog-ok")
                    .is_some_and(|button| button.disabled() == Some(true))
        })
        .await;
        click_when_present(window, title, cx).await;
        cx.update_window(window, |_, window, cx| {
            window.input("Edited application commit", cx)
        })
        .unwrap();
        cx.wait_for(window, timeout, |window, _| {
            window
                .try_find("dialog-ok")
                .is_some_and(|button| button.disabled() != Some(true))
        })
        .await;
        click_when_present(window, keyed_id("ai-compose-up", "2"), cx).await;
        assert_eq!(server.requests().len(), 1);
        assert_eq!(repo.head().unwrap(), base);
        assert_eq!(repo.git(&["diff", "--cached"]).unwrap(), staged);
        assert_eq!(
            repo.read("app.txt").unwrap(),
            "staged application\nprivate working token\n"
        );
        cx.update_window(window, |_, window, cx| window.click("dialog-ok", cx))
            .unwrap();
        cx.wait_for(window, timeout, |window, _| composed(window))
            .await;
        assert_eq!(
            repo.git(&["log", "-2", "--format=%s"]).unwrap(),
            "Second suggestion\nEdited application commit\n"
        );
        assert_eq!(
            repo.git(&["show", "HEAD^:app.txt"]).unwrap(),
            "staged application\n"
        );
        assert!(repo.git(&["show", "HEAD^:test.txt"]).is_err());
        assert_eq!(
            repo.read("app.txt").unwrap(),
            "staged application\nprivate working token\n"
        );
    }

    #[gpui_kit::test]
    async fn ai_compose_commits_sends_and_applies_large_staging(cx: &mut TestAppContext) {
        let config = tempfile::tempdir().unwrap();
        let repo = TestRepo::new().unwrap();
        let mut original = String::new();
        let mut staged = String::new();
        let payload = "example ".repeat(425);
        for hunk in 1..=82 {
            original.push_str(&format!("before-{hunk}\n"));
            staged.push_str(&format!("after-{hunk} {payload}\n"));
            for line in 0..8 {
                let context = format!("context {hunk}/{line}\n");
                original.push_str(&context);
                staged.push_str(&context);
            }
        }
        repo.write("app.txt", &original).unwrap();
        repo.git(&["config", "user.name", "Compose Test"]).unwrap();
        repo.git(&["config", "user.email", "compose-test@example.test"])
            .unwrap();
        repo.git(&["config", "commit.gpgsign", "false"]).unwrap();
        let head = repo.commit_all("Initial").unwrap();
        repo.write("app.txt", &staged).unwrap();
        repo.write("test.txt", "new test coverage\n").unwrap();
        repo.git(&["add", "--", "app.txt", "test.txt"]).unwrap();
        let tree = repo.git(&["write-tree"]).unwrap();
        let index_path = repo.location.git_dir.join("index");
        let index = std::fs::read(&index_path).unwrap();
        let working = format!("{staged}private unstaged notes\n");
        repo.write("app.txt", &working).unwrap();

        cx.executor().allow_parking();
        let server = cx.update(|cx| {
            cx.set_reduce_motion(true);
            init_test_app(config.path(), cx);
            mock_chatgpt(
                cx,
                serde_json::json!({"groups": [
                    {"title": "Add the last change and its test", "body": "", "unit_ids": [82, 83]},
                    {"title": "Update the other sections", "body": "", "unit_ids": (1..82).collect::<Vec<_>>()}
                ]}),
            )
        });
        let (window, _) = open_workspace(&repo, cx);
        let timeout = Duration::from_secs(20);
        cx.wait_for(window, timeout, |window, _| {
            window
                .try_find("ai-compose-commits")
                .is_some_and(|button| button.disabled() != Some(true))
        })
        .await;
        click_when_present(window, "ai-compose-commits".into(), cx).await;
        cx.wait_for(window, timeout, |window, _| {
            window.try_find("ai-compose-details").is_some()
        })
        .await;
        assert!(server.requests().is_empty());
        click_when_present(window, "dialog-ok".into(), cx).await;
        cx.wait_for(window, timeout, |window, _| {
            window.try_find(keyed_id("ai-compose-title", "1")).is_some()
        })
        .await;
        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        let evidence = chatgpt_evidence(&requests[0]);
        for hunk in 1..=82 {
            assert!(evidence.contains(&format!("+after-{hunk} ")));
        }
        assert!(evidence.contains("+new test coverage"));
        assert!(!evidence.contains("private unstaged notes"));
        assert_eq!(repo.head().unwrap(), head);

        click_when_present(window, "dialog-ok".into(), cx).await;
        cx.wait_for(window, timeout, |window, _| composed(window))
            .await;
        assert_eq!(repo.git(&["rev-parse", "HEAD^{tree}"]).unwrap(), tree);
        assert_eq!(
            repo.git(&["rev-parse", "HEAD~2"]).unwrap().trim(),
            head.to_string()
        );
        let first = original.replace("before-82\n", &format!("after-82 {payload}\n"));
        assert_eq!(repo.git(&["show", "HEAD^:app.txt"]).unwrap(), first);
        assert_eq!(
            repo.git(&["show", "HEAD^:test.txt"]).unwrap(),
            "new test coverage\n"
        );
        assert_eq!(std::fs::read(index_path).unwrap(), index);
        assert_eq!(repo.read("app.txt").unwrap(), working);
    }

    #[gpui_kit::test]
    async fn ai_compose_commits_blocks_large_staging_without_sending(cx: &mut TestAppContext) {
        let config = tempfile::tempdir().unwrap();
        cx.executor().allow_parking();
        let server = cx.update(|cx| {
            cx.set_reduce_motion(true);
            init_test_app(config.path(), cx);
            mock_chatgpt(cx, serde_json::json!({}))
        });
        let repo = TestRepo::new().unwrap();
        let head = repo.commit_all("Initial").unwrap();
        repo.write("large.txt", &"large change\n".repeat(45_000))
            .unwrap();
        repo.write("small.txt", "small change\n").unwrap();
        repo.git(&["add", "--", "large.txt", "small.txt"]).unwrap();
        let staged = repo.git(&["diff", "--cached"]).unwrap();
        let (window, _) = open_workspace(&repo, cx);
        let timeout = Duration::from_secs(15);
        cx.wait_for(window, timeout, |window, _| {
            window
                .try_find("ai-compose-commits")
                .is_some_and(|button| button.disabled() != Some(true))
        })
        .await;
        click_when_present(window, "ai-compose-commits".into(), cx).await;
        cx.wait_for(window, timeout, |window, _| {
            window.try_find("ai-compose-error").is_some()
        })
        .await;
        cx.update_window(window, |_, window, cx| {
            assert!(window.try_find("dialog-ok").is_none());
            assert!(window.try_find("ai-compose-evidence").is_none());
            window.click("dialog-cancel", cx);
        })
        .unwrap();
        cx.wait_for(window, timeout, |window, _| {
            window.try_find("ai-compose-error").is_none()
        })
        .await;
        assert!(server.requests().is_empty());
        assert_eq!(repo.head().unwrap(), head);
        assert_eq!(repo.git(&["diff", "--cached"]).unwrap(), staged);
    }

    #[gpui_kit::test]
    async fn ai_compose_commits_copies_failure_details_without_changes(cx: &mut TestAppContext) {
        let config = tempfile::tempdir().unwrap();
        cx.executor().allow_parking();
        let server = cx.update(|cx| {
            cx.set_reduce_motion(true);
            init_test_app(config.path(), cx);
            mock_chatgpt_reply(cx, || Reply {
                status: 400,
                headers: vec![
                    ("Content-Type".into(), "application/json".into()),
                    ("x-request-id".into(), "req_fixture".into()),
                ],
                body: r#"{"error":{"code":"subscription_sharing_unsupported_capability"}}"#.into(),
            })
        });
        let repo = TestRepo::new().unwrap();
        let head = repo.commit_all("Initial").unwrap();
        repo.write("app.txt", "staged application\n").unwrap();
        repo.write("test.txt", "staged regression test\n").unwrap();
        repo.git(&["add", "--", "app.txt", "test.txt"]).unwrap();
        let (window, _) = open_workspace(&repo, cx);
        let timeout = Duration::from_secs(15);
        cx.wait_for(window, timeout, |window, _| {
            window
                .try_find("ai-compose-commits")
                .is_some_and(|button| button.disabled() != Some(true))
        })
        .await;
        click_when_present(window, "ai-compose-commits".into(), cx).await;
        cx.wait_for(window, timeout, |window, _| {
            window.try_find("ai-compose-details").is_some()
        })
        .await;
        click_when_present(window, "dialog-ok".into(), cx).await;
        click_when_present(window, "ai-compose-copy-error".into(), cx).await;
        let details = cx.read_from_clipboard().unwrap().text().unwrap();
        for expected in [
            "test-model",
            "HTTP 400",
            "subscription_sharing_unsupported_capability",
            "req_fixture",
        ] {
            assert!(details.contains(expected), "{details}");
        }
        assert!(!details.contains("staged"), "{details}");
        assert_eq!(server.requests().len(), 1);
        assert_eq!(repo.head().unwrap(), head);
    }
}
