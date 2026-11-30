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
    checkbox::Checkbox,
    h_flex,
    input::{InputState, TextareaState},
    v_flex,
};
use gpui_kit::{
    AnyElement, App, AppContext as _, Entity, InteractiveElement as _, IntoElement,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _,
    TestSupportExt as _, Window, div, prelude::FluentBuilder as _, px,
};
use ryft_ai::{DraftKind, DraftText, PrDraft};
use ryft_git::{BranchInfo, PrAiEvidence, PrAiTips, local_branch_info, pr_ai_evidence, pr_ai_tips};

use crate::{
    ai_requests::{self, Provider},
    keyed_id,
    repository::Repository,
    workspace::AppServices,
};

const STALE: &str = "The base or source branch changed. Regenerate or keep your text.";

#[derive(Clone, PartialEq, Eq)]
struct Scope {
    workdir: PathBuf,
    remote: String,
    base: SharedString,
    branch: SharedString,
    profile: String,
    provider: Provider,
}

impl Scope {
    fn tips(&self) -> Result<PrAiTips, ryft_git::GitError> {
        pr_ai_tips(&self.workdir, &self.remote, &self.base, &self.branch)
    }
}

#[derive(Default)]
pub(crate) struct DraftPanel {
    active: Option<Attempt>,
    applied: Option<(Scope, PrAiTips)>,
    manual_metadata: bool,
    stale: bool,
}

struct Attempt {
    scope: Scope,
    cancelled: Arc<AtomicBool>,
    input: Option<(PrAiTips, PrAiEvidence)>,
    included: Vec<bool>,
    prompt: Option<SharedString>,
    show_details: bool,
    pending: bool,
    draft: Option<DraftText>,
    original_fields: (SharedString, SharedString),
    confirmed_fields: Option<(SharedString, SharedString)>,
    error: Option<SharedString>,
    error_info: Option<ai_requests::ErrorInfo>,
}

impl Attempt {
    fn rebuild(&mut self) {
        self.prompt = None;
        let Some((_, evidence)) = &self.input else {
            return;
        };
        if !self.included.contains(&true) {
            return;
        }
        let mut prompt = String::new();
        if !evidence.changes.omitted.is_empty() || self.included.contains(&false) {
            prompt.push_str("This is a selection of the branch changes.\n\n");
        }
        if !evidence.subjects.is_empty() {
            prompt.push_str("Commit subjects, newest first:\n");
            for subject in &evidence.subjects {
                prompt.push_str("- ");
                prompt.push_str(subject);
                prompt.push('\n');
            }
            if evidence.subjects_truncated {
                prompt.push_str("[More subjects omitted]\n");
            }
            prompt.push('\n');
        }
        for (patch, included) in evidence.changes.patches.iter().zip(&self.included) {
            if *included {
                prompt.push_str(&patch.text);
            }
        }
        self.prompt = Some(prompt.into());
    }
}

impl DraftPanel {
    pub(crate) fn cancel(&mut self) {
        if let Some(attempt) = self.active.take() {
            attempt.cancelled.store(true, Ordering::Release);
        }
    }

    pub(crate) fn block_create(&self, base: Option<&SharedString>) -> bool {
        self.active.is_some()
            || self.stale
            || self
                .applied
                .as_ref()
                .is_some_and(|(scope, _)| base != Some(&scope.base))
    }

    pub(crate) fn fresh_local(
        &mut self,
        workdir: &std::path::Path,
        remote: &str,
        base: &str,
        branch: &str,
    ) -> Result<Option<BranchInfo>, &'static str> {
        if self.active.is_some() || self.stale {
            return Err(STALE);
        }
        if let Some((scope, tips)) = &self.applied {
            if scope.remote != remote
                || scope.base.as_ref() != base
                || scope.branch.as_ref() != branch
                || !scope.tips().is_ok_and(|now| now == *tips)
            {
                self.stale = true;
                return Err(STALE);
            }
        } else if !self.manual_metadata {
            return Ok(None);
        }
        let local = local_branch_info(workdir, branch)
            .map_err(|_| "The source branch is no longer available.")?;
        if self
            .applied
            .as_ref()
            .is_some_and(|(_, tips)| tips.head != local.oid)
        {
            self.stale = true;
            return Err(STALE);
        }
        Ok(Some(local))
    }
}

#[derive(Clone)]
pub(crate) struct Fields {
    pub(crate) title: Entity<InputState>,
    pub(crate) description: Entity<TextareaState>,
}

impl Fields {
    fn values(&self, cx: &App) -> (SharedString, SharedString) {
        (
            self.title.read(cx).value(),
            self.description.read(cx).value(),
        )
    }
    fn set(&self, draft: DraftText, window: &mut Window, cx: &mut App) {
        self.title
            .update(cx, |title, cx| title.set_value(draft.title, window, cx));
        self.description.update(cx, |description, cx| {
            description.set_value(draft.body, window, cx)
        });
    }
}

pub(crate) struct BranchSelection {
    pub(crate) repository: Entity<Repository>,
    pub(crate) remote: String,
    pub(crate) base: Option<SharedString>,
    pub(crate) branch: SharedString,
}

impl BranchSelection {
    fn scope(&self, cx: &App) -> Option<Scope> {
        let services = AppServices::global(cx);
        if !services
            .workspace
            .as_ref()
            .and_then(|workspace| workspace.upgrade())
            .is_some_and(|workspace| workspace.read(cx).repository() == Some(&self.repository))
        {
            return None;
        }
        Some(Scope {
            workdir: self.repository.read(cx).workdir().to_path_buf(),
            remote: self.remote.clone(),
            base: self.base.clone()?,
            branch: self.branch.clone(),
            profile: services.active_profile().id.clone(),
            provider: Provider::active(cx)?,
        })
    }
}

pub(crate) fn render(
    state: &Entity<DraftPanel>,
    fields: Fields,
    selection: BranchSelection,
    cx: &App,
) -> AnyElement {
    let current = state.read(cx);
    let mut row = v_flex().gap_2();
    let scope = selection.scope(cx);
    let state = state.clone();
    if let Some(attempt) = &current.active {
        let close = state.clone();
        let cancel = Button::new("ai-pr-cancel")
            .small()
            .ghost()
            .label("Cancel Draft")
            .when(attempt.pending, |button| {
                button.tooltip("ChatGPT may still count a cancelled request.")
            })
            .on_click(move |_, _, cx| {
                let discarded = close.update(cx, |state, cx| {
                    let discarded = state
                        .active
                        .as_ref()
                        .is_some_and(|attempt| attempt.draft.is_some());
                    state.cancel();
                    cx.notify();
                    discarded
                });
                if discarded {
                    ai_requests::draft_resolved(DraftKind::PullRequest, false, cx);
                }
            });
        if scope.as_ref() != Some(&attempt.scope) {
            return row
                .child(STALE)
                .child(h_flex().justify_end().child(cancel))
                .into_any_element();
        }
        if let Some(error) = &attempt.error {
            row = row.child(
                h_flex()
                    .gap_2()
                    .items_start()
                    .child(
                        div()
                            .id("ai-pr-draft-error")
                            .flex_1()
                            .text_sm()
                            .text_color(cx.theme().danger)
                            .child(error.clone())
                            .test_support(),
                    )
                    .when_some(attempt.error_info.clone(), |row, info| {
                        row.child(ai_requests::error_actions("ai-pr", info))
                    }),
            );
        }
        if attempt.pending {
            return row
                .child(
                    h_flex()
                        .gap_2()
                        .child(div().flex_1().text_sm().child("Generating draft…"))
                        .child(cancel),
                )
                .into_any_element();
        }
        let Some((tips, evidence)) = &attempt.input else {
            return row
                .when(attempt.error.is_none(), |row| {
                    row.child("Reading branch changes…")
                })
                .child(h_flex().justify_end().child(cancel))
                .into_any_element();
        };
        let tips = *tips;
        let scope = attempt.scope.clone();
        if let Some(draft) = &attempt.draft {
            let apply = state.clone();
            return row
                .child(div().font_semibold().child(draft.title.clone()))
                .child(
                    div()
                        .id("ai-pr-preview")
                        .max_h(px(180.))
                        .overflow_y_scroll()
                        .child(draft.body.clone())
                        .test_support(),
                )
                .when(attempt.confirmed_fields.is_some(), |row| {
                    row.child("Replace both edited fields?")
                })
                .child(
                    h_flex().justify_end().gap_2().child(cancel).child(
                        Button::new("ai-pr-use-draft")
                            .small()
                            .primary()
                            .label(if attempt.confirmed_fields.is_some() {
                                "Replace Both Fields"
                            } else {
                                "Use Draft"
                            })
                            .on_click(move |_, window, cx| {
                                if selection.scope(cx).as_ref() != Some(&scope)
                                    || !scope.tips().is_ok_and(|now| now == tips)
                                {
                                    set_error(&apply, STALE, cx);
                                    return;
                                }
                                let values = fields.values(cx);
                                let draft = apply.update(cx, |state, cx| {
                                    let attempt = state.active.as_mut()?;
                                    if values != attempt.original_fields
                                        && attempt.confirmed_fields.as_ref() != Some(&values)
                                    {
                                        attempt.confirmed_fields = Some(values);
                                        cx.notify();
                                        return None;
                                    }
                                    let draft = attempt.draft.take()?;
                                    state.applied = Some((scope.clone(), tips));
                                    state.stale = false;
                                    state.active = None;
                                    cx.notify();
                                    Some(draft)
                                });
                                if let Some(draft) = draft {
                                    fields.set(draft, window, cx);
                                    ai_requests::draft_resolved(DraftKind::PullRequest, true, cx);
                                }
                            }),
                    ),
                )
                .into_any_element();
        }
        let selected = attempt
            .included
            .iter()
            .filter(|&&selected| selected)
            .count();
        row = row.child(div().text_sm().child(match selected {
            0 if evidence.changes.patches.is_empty() => "No file changes can be shared.".into(),
            0 => "Select at least one file in Details.".into(),
            1 => "Changes from 1 file will be shared with OpenAI.".into(),
            count => format!("Changes from {count} files will be shared with OpenAI."),
        }));
        if attempt.show_details {
            row = row.child(review_details(&state, attempt, evidence, cx));
        }
        let details = state.clone();
        let submit = state.clone();
        let paused = ai_requests::plan_paused(&scope.provider, cx);
        row.child(
            h_flex()
                .gap_2()
                .child(
                    Button::new("ai-pr-details")
                        .small()
                        .ghost()
                        .label(if attempt.show_details {
                            "Hide Details"
                        } else {
                            "Show Details"
                        })
                        .on_click(move |_, _, cx| {
                            details.update(cx, |panel, cx| {
                                if let Some(attempt) = &mut panel.active {
                                    attempt.show_details = !attempt.show_details;
                                    cx.notify();
                                }
                            })
                        }),
                )
                .child(div().flex_1())
                .child(cancel)
                .child(
                    Button::new("ai-pr-send")
                        .small()
                        .primary()
                        .label(if paused {
                            "Try Again"
                        } else {
                            "Generate Draft"
                        })
                        .disabled(attempt.prompt.is_none())
                        .on_click(move |_, _, cx| send(&submit, cx)),
                ),
        )
        .into_any_element()
    } else {
        if current.stale || current.block_create(selection.base.as_ref()) {
            let clear = state.clone();
            row = row
                .child(div().text_sm().text_color(cx.theme().warning).child(STALE))
                .child(
                    Button::new("ai-pr-keep")
                        .small()
                        .outline()
                        .label("Keep My Text")
                        .on_click(move |_, _, cx| {
                            clear.update(cx, |state, cx| {
                                state.applied = None;
                                state.stale = false;
                                state.manual_metadata = true;
                                cx.notify();
                            });
                        }),
                );
        }
        if let Some(scope) = scope {
            row = row.child(
                Button::new("ai-generate-pr-draft")
                    .small()
                    .outline()
                    .label(if current.applied.is_some() {
                        "Regenerate"
                    } else {
                        "Generate PR Draft…"
                    })
                    .on_click(move |_, _, cx| begin(&state, scope.clone(), fields.values(cx), cx)),
            );
        }
        row.into_any_element()
    }
}

fn review_details(
    state: &Entity<DraftPanel>,
    attempt: &Attempt,
    evidence: &PrAiEvidence,
    cx: &App,
) -> impl IntoElement {
    let scope = &attempt.scope;
    v_flex()
        .gap_2()
        .child(div().text_xs().child(attempt.scope.provider.billing()))
        .child(
            div()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(format!(
                    "Compared with {}/{} as last fetched. Check for secrets before generating.",
                    scope.remote, scope.base
                )),
        )
        .child(
            v_flex()
                .gap_1()
                .max_h(px(100.))
                .id("ai-pr-patches")
                .overflow_y_scroll()
                .children(
                    evidence
                        .changes
                        .patches
                        .iter()
                        .enumerate()
                        .map(|(index, patch)| {
                            let options = state.clone();
                            Checkbox::new(keyed_id("ai-pr-path", index.to_string()))
                                .label(patch.path.escape_debug().to_string())
                                .checked(attempt.included[index])
                                .on_change(move |checked, _, cx| {
                                    options.update(cx, |panel, cx| {
                                        if let Some(attempt) = &mut panel.active {
                                            attempt.included[index] = *checked;
                                            attempt.rebuild();
                                            cx.notify();
                                        }
                                    });
                                })
                        }),
                )
                .children(evidence.changes.omitted.iter().map(|(path, reason)| {
                    div().text_xs().child(format!("Skipped: {path} ({reason})"))
                })),
        )
        .when_some(attempt.prompt.clone(), |view, prompt| {
            view.child(
                div()
                    .id("ai-pr-prompt")
                    .max_h(px(180.))
                    .overflow_y_scroll()
                    .text_xs()
                    .child(prompt)
                    .test_support(),
            )
        })
}

fn begin(
    state: &Entity<DraftPanel>,
    scope: Scope,
    original_fields: (SharedString, SharedString),
    cx: &mut App,
) {
    let cancelled = Arc::new(AtomicBool::new(false));
    state.update(cx, |state, cx| {
        state.active = Some(Attempt {
            scope: scope.clone(),
            cancelled: cancelled.clone(),
            input: None,
            included: Vec::new(),
            prompt: None,
            show_details: false,
            pending: false,
            draft: None,
            original_fields,
            confirmed_fields: None,
            error: None,
            error_info: None,
        });
        cx.notify();
    });
    let task = cx.background_spawn(async move {
        let tips = scope.tips()?;
        let evidence = pr_ai_evidence(&scope.workdir, tips.base, tips.head)?;
        Ok::<_, ryft_git::GitError>((tips, evidence))
    });
    let state = state.clone();
    cx.spawn(async move |cx| {
        let result = task.await;
        state.update(cx, |state, cx| {
            if let Some(attempt) = &mut state.active
                && Arc::ptr_eq(&attempt.cancelled, &cancelled)
            {
                match result {
                    Ok(evidence) => {
                        attempt.included = vec![true; evidence.1.changes.patches.len()];
                        attempt.input = Some(evidence);
                        attempt.rebuild();
                    }
                    Err(ryft_git::GitError::Invalid(message)) => {
                        attempt.error = Some(message.into())
                    }
                    Err(_) => {
                        attempt.error = Some("Ryft could not read the selected branches.".into())
                    }
                }
                cx.notify();
            }
        });
    })
    .detach();
}

fn send(state: &Entity<DraftPanel>, cx: &mut App) {
    let Some(attempt) = state.read(cx).active.as_ref() else {
        return;
    };
    if attempt.pending {
        return;
    }
    if !attempt
        .input
        .as_ref()
        .is_some_and(|(tips, _)| attempt.scope.tips().is_ok_and(|current| current == *tips))
    {
        set_error(state, STALE, cx);
        return;
    }
    let Some(prompt) = attempt.prompt.clone() else {
        return;
    };
    let token = attempt.cancelled.clone();
    let scope = attempt.scope.clone();
    let worker = ai_requests::generate(
        &scope.workdir,
        &scope.profile,
        &scope.provider,
        DraftKind::PullRequest,
        prompt,
        token.clone(),
        PrDraft::parse,
        cx,
    );
    let task = match worker {
        Ok(worker) => worker,
        Err(error) => {
            set_error(state, error, cx);
            return;
        }
    };
    state.update(cx, |state, cx| {
        if let Some(attempt) = &mut state.active {
            attempt.pending = true;
            attempt.error = None;
            attempt.error_info = None;
            cx.notify();
        }
    });
    let state = state.clone();
    cx.spawn(async move |cx| {
        let result = task.await;
        state.update(cx, |state, cx| {
            if let Some(attempt) = &mut state.active
                && Arc::ptr_eq(&attempt.cancelled, &token)
            {
                attempt.pending = false;
                if token.load(Ordering::Acquire) {
                    attempt.error = Some(STALE.into());
                    attempt.error_info = None;
                } else {
                    match result {
                        Ok(draft) => attempt.draft = Some(draft),
                        Err(failure) => {
                            attempt.error_info = Some(
                                attempt
                                    .scope
                                    .provider
                                    .failure_info(DraftKind::PullRequest, &failure),
                            );
                            attempt.error = Some(ai_requests::draft_failure(failure.into_error()));
                        }
                    }
                }
                cx.notify();
            }
        });
    })
    .detach();
}

fn set_error(state: &Entity<DraftPanel>, error: &'static str, cx: &mut App) {
    state.update(cx, |state, cx| {
        if let Some(attempt) = &mut state.active {
            attempt.error = Some(error.into());
            attempt.error_info = None;
        }
        cx.notify();
    });
}
