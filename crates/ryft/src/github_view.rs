use std::{ops::Range, rc::Rc};

use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, IndexPath, Sizable as _, StyledExt as _,
    WindowExt as _,
    button::{Button, ButtonVariants as _},
    checkbox::Checkbox,
    dialog::{DialogAction, DialogClose, DialogFooter},
    diff::{DiffLineRange, DiffSide},
    h_flex,
    input::{Input, InputState, Textarea, TextareaState},
    notification::Notification,
    scroll::Scrollbar,
    select::{Select, SelectState},
    spinner::Spinner,
    tooltip::Tooltip,
    v_flex,
};
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, FocusHandle, Focusable,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, UniformListScrollHandle, Window,
    div, prelude::FluentBuilder as _, px, uniform_list,
};
use ryft_git::{Oid, Operation, SwitchTarget};
use ryft_github::{
    CheckState, CommitChecks, Job, Label, MergeMethod, NewPullRequest, NewReviewComment,
    PullRequest, ReviewEvent, ReviewSide, WorkflowRun,
};

#[cfg(feature = "chatgpt-plan-preview")]
use crate::ai_pr;
use crate::{
    detail_panel,
    dialogs::{dialog_buttons, focus_once},
    github::{
        self, Credentials, GitHubRepository, PullDetail, RunControl, check_icon, duration_between,
        relative_time, run_label,
    },
    keyed_id,
    repository::{FileSource, OpenFile, Repository, Selection, short_sha},
    workspace::AppServices,
};

const LOG_ROW_HEIGHT: f32 = 18.;

fn state_label(state: CheckState) -> &'static str {
    match state {
        CheckState::Success => "Succeeded",
        CheckState::Failure => "Failed",
        CheckState::Pending => "In progress",
        CheckState::Neutral => "Skipped or cancelled",
    }
}

/// The CI badge shown next to a commit in the graph.
pub fn render_commit_checks(oid: Oid, checks: &CommitChecks, cx: &App) -> AnyElement {
    let summary: SharedString = checks
        .runs
        .iter()
        .map(|(name, state)| format!("{name}: {}", state_label(*state)))
        .collect::<Vec<_>>()
        .join("\n")
        .into();
    div()
        .id(keyed_id("commit-checks", oid.to_string()))
        .flex_none()
        .child(check_icon(checks.state, cx).xsmall())
        .tooltip(move |window, cx| Tooltip::new(summary.clone()).build(window, cx))
        .into_any_element()
}

fn section_title(title: &'static str, cx: &App) -> impl IntoElement {
    div()
        .text_xs()
        .font_semibold()
        .text_color(cx.theme().muted_foreground)
        .child(title)
}

fn open_button(id: &'static str, url: &str) -> Button {
    let url = url.to_string();
    Button::new(id)
        .outline()
        .small()
        .icon(IconName::ExternalLink)
        .label("Open on GitHub")
        .on_click(move |_, _, cx| cx.open_url(&url))
}

fn missing(message: &'static str, cx: &App) -> AnyElement {
    div()
        .p_4()
        .text_sm()
        .text_color(cx.theme().muted_foreground)
        .child(message)
        .into_any_element()
}

/// Detail panel content for a selected pull request.
pub fn render_pull_request(
    github: &Entity<GitHubRepository>,
    repository: &Entity<Repository>,
    number: u64,
    cx: &App,
) -> AnyElement {
    let state = github.read(cx);
    let Some(pull) = state.pull(number).cloned() else {
        return missing("This pull request is closed or no longer available.", cx);
    };
    let checks = ryft_git::parse_oid(&pull.head.sha)
        .ok()
        .and_then(|oid| state.checks(oid).cloned());
    let (badge, badge_color) = if pull.draft {
        ("Draft", cx.theme().muted_foreground)
    } else {
        ("Open", cx.theme().success)
    };
    let checkout_github = github.clone();
    let checkout_repository = repository.clone();
    let body = pull.body.clone().unwrap_or_default();
    v_flex()
        .id("pull-request-detail")
        .size_full()
        .overflow_y_scroll()
        .p_4()
        .gap_3()
        .child(
            h_flex()
                .gap_2()
                .text_sm()
                .child(
                    div()
                        .px_2()
                        .rounded_full()
                        .border_1()
                        .border_color(badge_color)
                        .text_color(badge_color)
                        .text_xs()
                        .child(badge),
                )
                .child(
                    div()
                        .text_color(cx.theme().muted_foreground)
                        .child(format!("#{}", pull.number)),
                ),
        )
        .child(div().text_lg().font_semibold().child(pull.title.clone()))
        .child(
            div()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(format!(
                    "{} opened this {}",
                    pull.user.login,
                    relative_time(&pull.created_at)
                )),
        )
        .child(
            h_flex()
                .gap_1p5()
                .text_xs()
                .font_family(cx.theme().mono_font_family.clone())
                .child(branch_pill(&pull.head.branch, cx))
                .child(Icon::new(IconName::ArrowRight).xsmall())
                .child(branch_pill(&pull.base.branch, cx)),
        )
        .child(
            h_flex()
                .gap_2()
                .flex_wrap()
                .child(
                    Button::new("pull-request-checkout")
                        .primary()
                        .small()
                        .label("Check Out")
                        .on_click(move |_, _, cx| {
                            checkout_pull_request(
                                &checkout_repository,
                                &checkout_github,
                                number,
                                cx,
                            )
                        }),
                )
                .child({
                    let github = github.clone();
                    let title: SharedString = pull.title.clone().into();
                    Button::new("pull-request-merge")
                        .outline()
                        .small()
                        .label("Merge…")
                        .on_click(move |_, window, cx| {
                            open_merge_pull_request(
                                github.clone(),
                                number,
                                title.clone(),
                                window,
                                cx,
                            )
                        })
                })
                .when_some(Credentials::active(cx), |this, credentials| {
                    let github = github.clone();
                    let own = credentials.login() == pull.user.login;
                    let drafts = state.review_drafts(number).len();
                    let label = if drafts == 0 {
                        "Review…".to_string()
                    } else {
                        format!("Review ({drafts})…")
                    };
                    this.child(
                        Button::new("pull-request-review")
                            .outline()
                            .small()
                            .label(label)
                            .on_click(move |_, window, cx| {
                                open_review_pull_request(github.clone(), number, own, window, cx)
                            }),
                    )
                })
                .child({
                    let github = github.clone();
                    Button::new("pull-request-close")
                        .ghost()
                        .small()
                        .label("Close…")
                        .on_click(move |_, window, cx| {
                            let github = github.clone();
                            crate::dialogs::confirm(
                                crate::dialogs::Confirmation::new(
                                    format!("Close pull request #{number}?"),
                                    "Close",
                                )
                                .description("It can be reopened on GitHub."),
                                move |_, cx| {
                                    github.update(cx, |github, cx| {
                                        github.finish_pull(number, None, cx)
                                    })
                                },
                                window,
                                cx,
                            )
                        })
                })
                .child(open_button("pull-request-open", &pull.html_url)),
        )
        .child(render_pull_status(state.pull_detail(number), cx))
        .child(render_pull_files(github, repository, number, cx))
        .when_some(checks, |this, checks| {
            this.child(section_title("CHECKS", cx))
                .child(
                    v_flex()
                        .gap_1()
                        .children(checks.runs.iter().map(|(name, state)| {
                            h_flex()
                                .gap_2()
                                .text_sm()
                                .child(check_icon(*state, cx).small())
                                .child(div().flex_1().truncate().child(name.clone()))
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(state_label(*state)),
                                )
                        })),
                )
        })
        .child(section_title("DESCRIPTION", cx))
        .child(if body.trim().is_empty() {
            div()
                .text_sm()
                .italic()
                .text_color(cx.theme().muted_foreground)
                .child("No description provided.")
                .into_any_element()
        } else {
            v_flex()
                .text_sm()
                .children(body.lines().map(|line| {
                    div()
                        .min_h(px(16.))
                        .child(SharedString::from(line.trim_end().to_string()))
                }))
                .into_any_element()
        })
        .into_any_element()
}

fn review_label(state: &str) -> &'static str {
    match state {
        "APPROVED" => "approved",
        "CHANGES_REQUESTED" => "requested changes",
        _ => "review dismissed",
    }
}

/// Merge state and reviews of a pull request, loaded when it is selected.
fn render_pull_status(detail: Option<&PullDetail>, cx: &App) -> AnyElement {
    let Some(detail) = detail else {
        return div().into_any_element();
    };
    let merge_line = match &detail.status {
        None if detail.loading => Some(("Checking merge status…", cx.theme().muted_foreground)),
        None => None,
        Some(status) => Some(match (status.mergeable, status.mergeable_state.as_str()) {
            (_, "dirty") | (Some(false), _) => (
                "This branch has conflicts that must be resolved",
                cx.theme().danger,
            ),
            (_, "blocked") => (
                "Merging is blocked by required reviews or checks",
                cx.theme().warning,
            ),
            (_, "behind") => ("The branch is behind its base", cx.theme().warning),
            (_, "unstable") => ("Some checks are failing or pending", cx.theme().warning),
            (None, _) => (
                "GitHub is checking mergeability…",
                cx.theme().muted_foreground,
            ),
            (Some(true), _) => ("Ready to merge", cx.theme().success),
        }),
    };
    v_flex()
        .gap_1()
        .text_sm()
        .when_some(merge_line, |this, (text, color)| {
            this.child(div().text_color(color).child(text))
        })
        .children(detail.reviews.iter().map(|(login, state)| {
            let color = match state.as_str() {
                "APPROVED" => cx.theme().success,
                "CHANGES_REQUESTED" => cx.theme().danger,
                _ => cx.theme().muted_foreground,
            };
            h_flex()
                .gap_1()
                .text_xs()
                .child(
                    div()
                        .font_semibold()
                        .child(SharedString::from(login.clone())),
                )
                .child(div().text_color(color).child(review_label(state)))
        }))
        .into_any_element()
}

fn open_merge_pull_request(
    github: Entity<GitHubRepository>,
    number: u64,
    title: SharedString,
    window: &mut Window,
    cx: &mut App,
) {
    let methods = [MergeMethod::Merge, MergeMethod::Squash, MergeMethod::Rebase];
    let labels: Vec<SharedString> = methods.iter().map(|method| method.label().into()).collect();
    let select = cx.new(|cx| SelectState::new(labels, Some(IndexPath::default()), window, cx));
    window.open_dialog(cx, move |dialog, _, cx| {
        let ok_select = select.clone();
        let github = github.clone();
        dialog
            .title(format!("Merge pull request #{number}?"))
            .w(px(460.))
            .child(
                v_flex()
                    .gap_3()
                    .child(div().text_sm().child(title.clone()))
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child("GitHub merges the pull request into its base branch."),
                    )
                    .child(Select::new(&select).id("pull-request-merge-method")),
            )
            .footer(dialog_buttons("Merge"))
            .on_ok(move |_, _, cx| {
                let index = ok_select
                    .read(cx)
                    .selected_index(cx)
                    .map_or(0, |index| index.row);
                let method = methods.get(index).copied().unwrap_or(MergeMethod::Merge);
                github.update(cx, |github, cx| {
                    github.finish_pull(number, Some(method), cx)
                });
                true
            })
    });
}

/// The files a pull request changes; clicking one shows GitHub's diff of it.
fn render_pull_files(
    github: &Entity<GitHubRepository>,
    repository: &Entity<Repository>,
    number: u64,
    cx: &App,
) -> AnyElement {
    let detail = github.read(cx).pull_detail(number);
    let files = detail.and_then(|detail| detail.files.clone());
    let loading = detail.is_none_or(|detail| detail.loading);
    let open_path = repository
        .read(cx)
        .open_file()
        .filter(|open| open.source == FileSource::PullRequest(number))
        .map(|open| open.path.clone());
    let body = match files {
        Some(files) => v_flex()
            .children(files.changed.iter().map(|file| {
                let selected = open_path.as_deref() == Some(file.path.as_str());
                let path = file.path.clone();
                let repository = repository.clone();
                detail_panel::render_changed_file(file, selected, cx).on_click(move |_, _, cx| {
                    let path = path.clone();
                    repository.update(cx, |repository, cx| {
                        repository.set_open_file(
                            Some(OpenFile {
                                source: FileSource::PullRequest(number),
                                path,
                                force: false,
                            }),
                            cx,
                        )
                    })
                })
            }))
            .into_any_element(),
        None => div()
            .text_sm()
            .text_color(cx.theme().muted_foreground)
            .child(if loading {
                "Loading files…"
            } else {
                "Couldn't load the changed files."
            })
            .into_any_element(),
    };
    v_flex()
        .gap_1()
        .child(section_title("CHANGED FILES", cx))
        .child(body)
        .into_any_element()
}

/// Asks for the verdict and summary of a review of pull request `number`,
/// which includes the drafted line comments.
fn open_review_pull_request(
    github: Entity<GitHubRepository>,
    number: u64,
    own: bool,
    window: &mut Window,
    cx: &mut App,
) {
    // GitHub doesn't let authors approve or request changes on their own pull request.
    let events = if own {
        vec![ReviewEvent::Comment]
    } else {
        vec![
            ReviewEvent::Comment,
            ReviewEvent::Approve,
            ReviewEvent::RequestChanges,
        ]
    };
    let labels: Vec<SharedString> = events.iter().map(|event| event.label().into()).collect();
    let select = cx.new(|cx| SelectState::new(labels, Some(IndexPath::default()), window, cx));
    let body = cx.new(|cx| {
        TextareaState::new(window, cx)
            .auto_grow(4, 12)
            .placeholder("Leave a comment")
    });
    let drafts = github.read(cx).review_drafts(number).len();
    window.open_dialog(cx, move |dialog, _, cx| {
        let ok_select = select.clone();
        let ok_body = body.clone();
        let github = github.clone();
        let events = events.clone();
        dialog
            .title(format!("Review pull request #{number}"))
            .w(px(520.))
            .child(
                v_flex()
                    .gap_3()
                    .child(Select::new(&select).id("pull-request-review-event"))
                    .child(Textarea::new(&body))
                    .when(drafts > 0, |this| {
                        this.child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(if drafts == 1 {
                                    "1 line comment will be included".to_string()
                                } else {
                                    format!("{drafts} line comments will be included")
                                }),
                        )
                    }),
            )
            .footer(dialog_buttons("Submit Review"))
            .on_ok(move |_, _, cx| {
                let index = ok_select
                    .read(cx)
                    .selected_index(cx)
                    .map_or(0, |index| index.row);
                let event = events.get(index).copied().unwrap_or(ReviewEvent::Comment);
                let text = ok_body.read(cx).value().trim().to_string();
                let has_drafts = !github.read(cx).review_drafts(number).is_empty();
                let needs_text = match event {
                    ReviewEvent::RequestChanges => true,
                    ReviewEvent::Comment => !has_drafts,
                    ReviewEvent::Approve => false,
                };
                if needs_text && text.is_empty() {
                    return false;
                }
                github.update(cx, |github, cx| {
                    github.submit_review(number, event, text, cx)
                });
                true
            })
    });
}

/// Asks for a comment on the lines of `range` in pull request `number`, kept
/// as a draft until the review is submitted.
pub fn open_review_comment_dialog(
    github: Entity<GitHubRepository>,
    number: u64,
    range: DiffLineRange,
    window: &mut Window,
    cx: &mut App,
) {
    let review_side = |side: DiffSide| match side {
        DiffSide::Original => ReviewSide::Left,
        DiffSide::Modified => ReviewSide::Right,
    };
    let side = review_side(range.end_side());
    let (start, end) = (
        range.start().min(range.end()),
        range.start().max(range.end()),
    );
    let multi_line = range.side() == range.end_side() && range.start() != range.end();
    let (start_line, line) = if multi_line {
        (Some(start as u32), end as u32)
    } else {
        (None, range.end() as u32)
    };
    let title = match start_line {
        Some(start) => format!("Comment on lines {start}–{line}"),
        None => format!("Comment on line {line}"),
    };
    let path = range.path().to_string();
    let body = cx.new(|cx| {
        TextareaState::new(window, cx)
            .auto_grow(3, 10)
            .placeholder("Comment")
    });
    let focused = Rc::new(std::cell::Cell::new(false));
    window.open_dialog(cx, move |dialog, window, cx| {
        if !focused.replace(true) {
            body.update(cx, |body, cx| body.focus(window, cx));
        }
        let ok_body = body.clone();
        let github = github.clone();
        let path = path.clone();
        dialog
            .title(title.clone())
            .w(px(520.))
            .child(Textarea::new(&body))
            .footer(dialog_buttons("Add Comment"))
            .on_ok(move |_, _, cx| {
                let text = ok_body.read(cx).value().trim().to_string();
                if text.is_empty() {
                    return false;
                }
                let comment = NewReviewComment {
                    path: path.clone(),
                    body: text,
                    line,
                    side,
                    start_line,
                    start_side: start_line.map(|_| side),
                };
                github.update(cx, |github, cx| {
                    github.add_review_comment(number, comment, cx)
                });
                true
            })
    });
}

fn label_pill(label: &Label, cx: &App) -> impl IntoElement {
    let color = u32::from_str_radix(&label.color, 16)
        .map(gpui_kit::rgb)
        .map(gpui_kit::Hsla::from)
        .unwrap_or(cx.theme().muted_foreground);
    div()
        .px_1p5()
        .rounded_full()
        .border_1()
        .border_color(color.opacity(0.6))
        .bg(color.opacity(0.18))
        .text_xs()
        .child(SharedString::from(label.name.clone()))
}

/// A branch name from an issue: `<number>-<words of the title>`.
pub fn issue_branch_name(number: u64, title: &str) -> String {
    let mut slug = String::new();
    for character in title.to_lowercase().chars() {
        if character.is_ascii_alphanumeric() {
            slug.push(character);
        } else if !slug.ends_with('-') && !slug.is_empty() {
            slug.push('-');
        }
        if slug.len() >= 40 {
            break;
        }
    }
    let slug = slug.trim_end_matches('-');
    if slug.is_empty() {
        format!("issue-{number}")
    } else {
        format!("{number}-{slug}")
    }
}

/// Detail panel content for a selected issue.
pub fn render_issue(github: &Entity<GitHubRepository>, number: u64, cx: &App) -> AnyElement {
    let Some(issue) = github.read(cx).issue(number).cloned() else {
        return missing("This issue is closed or no longer available.", cx);
    };
    let body = issue.body.clone().unwrap_or_default();
    v_flex()
        .id("issue-detail")
        .size_full()
        .overflow_y_scroll()
        .p_4()
        .gap_3()
        .child(
            h_flex()
                .gap_2()
                .text_sm()
                .child(
                    Icon::new(gpui_kit::assets::IconName::CircleDot)
                        .small()
                        .text_color(cx.theme().success),
                )
                .child(
                    div()
                        .text_color(cx.theme().muted_foreground)
                        .child(format!("Issue #{}", issue.number)),
                ),
        )
        .child(div().text_lg().font_semibold().child(issue.title.clone()))
        .child(
            div()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(format!(
                    "{} opened this {} · {} comments",
                    issue.user.login,
                    relative_time(&issue.created_at),
                    issue.comments
                )),
        )
        .when(!issue.labels.is_empty(), |this| {
            this.child(
                h_flex()
                    .gap_1()
                    .flex_wrap()
                    .children(issue.labels.iter().map(|label| label_pill(label, cx))),
            )
        })
        .child(
            h_flex()
                .gap_2()
                .child(
                    Button::new("issue-create-branch")
                        .primary()
                        .small()
                        .icon(gpui_kit::assets::IconName::GitBranchPlus)
                        .label("Create Branch")
                        .on_click(move |_, window, cx| {
                            window.dispatch_action(
                                Box::new(crate::CreateBranchForIssue { number }),
                                cx,
                            )
                        }),
                )
                .child(open_button("issue-open", &issue.html_url)),
        )
        .child(section_title("DESCRIPTION", cx))
        .child(render_body(&body, cx))
        .into_any_element()
}

fn render_body(body: &str, cx: &App) -> AnyElement {
    if body.trim().is_empty() {
        return div()
            .text_sm()
            .italic()
            .text_color(cx.theme().muted_foreground)
            .child("No description provided.")
            .into_any_element();
    }
    v_flex()
        .text_sm()
        .children(body.lines().map(|line| {
            div()
                .min_h(px(16.))
                .child(SharedString::from(line.trim_end().to_string()))
        }))
        .into_any_element()
}

fn branch_pill(name: &str, cx: &App) -> impl IntoElement {
    div()
        .px_1p5()
        .rounded(cx.theme().radius)
        .bg(cx.theme().secondary)
        .child(SharedString::from(name.to_string()))
}

/// Detail panel content for a selected Actions run.
pub fn render_workflow_run(
    github: &Entity<GitHubRepository>,
    repository: &Entity<Repository>,
    run_id: u64,
    cx: &App,
) -> AnyElement {
    let state = github.read(cx);
    let Some(run) = state.run(run_id).cloned() else {
        return missing("This run is no longer in the recent runs list.", cx);
    };
    let run_state = run.state();
    let jobs = state.jobs(run_id);
    let has_failures = jobs.is_some_and(|jobs| {
        jobs.jobs
            .iter()
            .any(|job| job.state() == CheckState::Failure)
    }) || run_state == CheckState::Failure;
    let commit = ryft_git::parse_oid(&run.head_sha).ok();
    let control = |id: &'static str, label: &'static str, control: RunControl| {
        let github = github.clone();
        Button::new(id)
            .outline()
            .small()
            .label(label)
            .on_click(move |_, _, cx| {
                github.update(cx, |github, cx| github.control_run(run_id, control, cx))
            })
    };
    let jobs_content = match jobs {
        None => h_flex()
            .gap_2()
            .text_sm()
            .child(Spinner::new().xsmall())
            .child("Loading jobs…")
            .into_any_element(),
        Some(jobs) if jobs.jobs.is_empty() => match &jobs.error {
            Some(error) => div()
                .text_sm()
                .text_color(cx.theme().danger)
                .child(error.clone())
                .into_any_element(),
            None if jobs.loading => h_flex()
                .gap_2()
                .text_sm()
                .child(Spinner::new().xsmall())
                .child("Loading jobs…")
                .into_any_element(),
            None => div()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child("This run has no jobs yet.")
                .into_any_element(),
        },
        Some(jobs) => v_flex()
            .gap_3()
            .children(
                jobs.jobs
                    .iter()
                    .map(|job| render_job(github, run_id, job, cx)),
            )
            .into_any_element(),
    };
    let select_repository = repository.clone();
    v_flex()
        .id("workflow-run-detail")
        .size_full()
        .overflow_y_scroll()
        .p_4()
        .gap_3()
        .child(
            h_flex().gap_2().child(check_icon(run_state, cx)).child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_lg()
                    .font_semibold()
                    .child(run.display_title.clone()),
            ),
        )
        .child(
            div()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child(run_summary(&run)),
        )
        .when_some(commit, |this, oid| {
            this.child(
                h_flex()
                    .gap_2()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child("Commit")
                    .child(
                        Button::new("workflow-run-commit")
                            .ghost()
                            .xsmall()
                            .label(short_sha(oid))
                            .on_click(move |_, _, cx| {
                                select_repository.update(cx, |repository, cx| {
                                    repository.select(Selection::Commit(oid), cx)
                                })
                            }),
                    ),
            )
        })
        .child(
            h_flex()
                .gap_2()
                .flex_wrap()
                .when(run_state == CheckState::Pending, |this| {
                    this.child(control("workflow-run-cancel", "Cancel", RunControl::Cancel))
                })
                .when(run_state != CheckState::Pending, |this| {
                    this.child(control(
                        "workflow-run-rerun",
                        "Re-run All",
                        RunControl::Rerun,
                    ))
                    .when(has_failures, |this| {
                        this.child(control(
                            "workflow-run-rerun-failed",
                            "Re-run Failed",
                            RunControl::RerunFailed,
                        ))
                    })
                })
                .child(open_button("workflow-run-open", &run.html_url)),
        )
        .child(section_title("JOBS", cx))
        .child(jobs_content)
        .into_any_element()
}

fn run_summary(run: &WorkflowRun) -> SharedString {
    let mut parts = vec![run_label(run).to_string(), run.event.clone()];
    if let Some(branch) = &run.head_branch {
        parts.push(branch.clone());
    }
    if let Some(actor) = &run.actor {
        parts.push(actor.login.clone());
    }
    parts.push(relative_time(&run.created_at).to_string());
    if let Some(duration) = duration_between(
        run.run_started_at.as_deref(),
        (run.state() != CheckState::Pending).then_some(run.updated_at.as_str()),
    ) {
        parts.push(duration.to_string());
    }
    parts.join(" · ").into()
}

fn render_job(github: &Entity<GitHubRepository>, run_id: u64, job: &Job, cx: &App) -> AnyElement {
    let duration = duration_between(job.started_at.as_deref(), job.completed_at.as_deref())
        .filter(|_| job.started_at.is_some());
    let log_github = github.clone();
    let log_job = job.clone();
    v_flex()
        .gap_1()
        .child(
            h_flex()
                .gap_2()
                .text_sm()
                .child(check_icon(job.state(), cx).small())
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .font_semibold()
                        .child(job.name.clone()),
                )
                .when_some(duration, |this, duration| {
                    this.child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(duration),
                    )
                })
                .child(
                    Button::new(keyed_id("job-log", job.id.to_string()))
                        .ghost()
                        .xsmall()
                        .label("View Log")
                        .on_click(move |_, _, cx| {
                            let job = log_job.clone();
                            log_github.update(cx, |github, cx| github.open_log(run_id, &job, cx))
                        }),
                ),
        )
        .child(
            v_flex()
                .pl_6()
                .gap_0p5()
                .children(job.steps.iter().map(|step| {
                    h_flex()
                        .gap_2()
                        .text_xs()
                        .child(check_icon(step.state(), cx).xsmall())
                        .child(div().flex_1().min_w_0().truncate().child(step.name.clone()))
                })),
        )
        .into_any_element()
}

/// Center view with the log of one Actions job.
pub struct LogView {
    github: Entity<GitHubRepository>,
    focus_handle: FocusHandle,
    scroll: UniformListScrollHandle,
    _subscription: Subscription,
}

impl LogView {
    pub fn new(github: Entity<GitHubRepository>, cx: &mut Context<Self>) -> Self {
        let subscription = cx.observe(&github, |_, _, cx| cx.notify());
        Self {
            github,
            focus_handle: cx.focus_handle(),
            scroll: UniformListScrollHandle::new(),
            _subscription: subscription,
        }
    }
}

impl Focusable for LogView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

fn render_log_line(number: usize, line: &SharedString, cx: &App) -> AnyElement {
    let (text, color, bold) = if let Some(rest) = line.strip_prefix("##[group]") {
        (
            SharedString::from(format!("▸ {rest}")),
            cx.theme().foreground,
            true,
        )
    } else if let Some(rest) = line.strip_prefix("##[error]") {
        (
            SharedString::from(rest.to_string()),
            cx.theme().danger,
            false,
        )
    } else if let Some(rest) = line.strip_prefix("##[warning]") {
        (
            SharedString::from(rest.to_string()),
            cx.theme().warning,
            false,
        )
    } else if line.starts_with("[command]") {
        (line.clone(), cx.theme().info, false)
    } else {
        (line.clone(), cx.theme().foreground, false)
    };
    h_flex()
        .h(px(LOG_ROW_HEIGHT))
        .px_3()
        .gap_3()
        .font_family(cx.theme().mono_font_family.clone())
        .text_xs()
        .child(
            div()
                .w(px(44.))
                .flex_none()
                .text_right()
                .text_color(cx.theme().muted_foreground)
                .child((number + 1).to_string()),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_color(color)
                .when(bold, |this| this.font_semibold())
                .child(text),
        )
        .into_any_element()
}

impl Render for LogView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(log) = self.github.read(cx).log() else {
            return div().into_any_element();
        };
        let title = log.title.clone();
        let lines = log.lines.clone();
        let loading = log.loading;
        let error = log.error.clone();
        let close = self.github.clone();
        let body = if let Some(error) = error {
            div()
                .p_4()
                .text_sm()
                .text_color(cx.theme().danger)
                .child(error)
                .into_any_element()
        } else if lines.is_empty() && loading {
            h_flex()
                .p_4()
                .gap_2()
                .text_sm()
                .child(Spinner::new().small())
                .child("Downloading log…")
                .into_any_element()
        } else {
            let count = lines.len();
            div()
                .relative()
                .size_full()
                .child(
                    uniform_list(
                        "job-log-lines",
                        count,
                        move |range: Range<usize>, _, cx: &mut App| {
                            range
                                .filter_map(|ix| {
                                    lines.get(ix).map(|line| render_log_line(ix, line, cx))
                                })
                                .collect()
                        },
                    )
                    .track_scroll(&self.scroll)
                    .size_full(),
                )
                .child(Scrollbar::vertical(&self.scroll))
                .into_any_element()
        };
        v_flex()
            .id("job-log")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(cx.theme().background)
            .child(
                h_flex()
                    .px_3()
                    .py_1p5()
                    .gap_2()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .child(
                        Button::new("job-log-close")
                            .ghost()
                            .small()
                            .icon(IconName::ArrowLeft)
                            .label("Back")
                            .on_click(move |_, _, cx| {
                                close.update(cx, |github, cx| github.close_log(cx))
                            }),
                    )
                    .child(
                        div()
                            .flex_1()
                            .truncate()
                            .text_sm()
                            .font_semibold()
                            .child(title),
                    )
                    .when(loading, |this| this.child(Spinner::new().xsmall())),
            )
            .child(div().flex_1().min_h_0().child(body))
            .into_any_element()
    }
}

/// Checks out a pull request: same-repository branches track the remote
/// branch, forks are fetched into `pr/<number>`.
pub fn checkout_pull_request(
    repository: &Entity<Repository>,
    github: &Entity<GitHubRepository>,
    number: u64,
    cx: &mut App,
) {
    let state = github.read(cx);
    let (Some(pull), Some(remote)) = (state.pull(number).cloned(), state.remote().cloned()) else {
        return;
    };
    let same_repository = same_repo(&pull, &remote.slug.to_string());
    repository.update(cx, |repository, cx| {
        let Some(snapshot) = repository.snapshot().cloned() else {
            return;
        };
        if same_repository {
            let branch = pull.head.branch.clone();
            if snapshot.local_branch(&branch).is_some() {
                repository.run(Operation::Switch(SwitchTarget::Local(branch)), cx);
                return;
            }
            let target = SwitchTarget::Remote {
                remote: remote.name.clone(),
                branch,
            };
            let fetched = snapshot.remote_branches.iter().any(|remote_branch| {
                remote_branch.remote == remote.name && remote_branch.name == pull.head.branch
            });
            if fetched {
                repository.run(Operation::Switch(target), cx);
            } else {
                repository.run_then(Operation::Fetch, cx, move |repository, succeeded, cx| {
                    if succeeded {
                        repository.run(Operation::Switch(target), cx);
                    }
                });
            }
        } else {
            let branch = format!("pr/{number}");
            if snapshot.local_branch(&branch).is_some() {
                repository.run(Operation::Switch(SwitchTarget::Local(branch)), cx);
                return;
            }
            let operation = Operation::FetchPullRequest {
                remote: remote.name.clone(),
                number,
                branch: branch.clone(),
            };
            repository.run_then(operation, cx, move |repository, succeeded, cx| {
                if succeeded {
                    repository.run(Operation::Switch(SwitchTarget::Local(branch)), cx);
                }
            });
        }
    });
}

fn notify_error(message: &'static str, window: &mut Window, cx: &mut App) {
    window.push_notification(Notification::warning(message), cx);
}

/// Opens the "Create Pull Request" dialog for `branch` (default: HEAD).
pub fn open_create_pull_request(
    repository: Entity<Repository>,
    github: Entity<GitHubRepository>,
    branch: Option<String>,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(remote) = github.read(cx).remote().cloned() else {
        notify_error("This repository has no GitHub remote.", window, cx);
        return;
    };
    if Credentials::active(cx).is_none() {
        let profile_id = AppServices::global(cx).active_profile().id.clone();
        github::open_device_sign_in(profile_id, window, cx);
        return;
    }
    let Some(snapshot) = repository.read(cx).snapshot().cloned() else {
        return;
    };
    let Some(branch) = branch.or_else(|| snapshot.head_branch().map(str::to_string)) else {
        notify_error("Check out a branch to create a pull request.", window, cx);
        return;
    };
    let Some(local) = snapshot.local_branch(&branch).cloned() else {
        return;
    };
    let existing = github
        .read(cx)
        .pulls()
        .iter()
        .find(|pull| pull.head.branch == branch && same_repo(pull, &remote.slug.to_string()))
        .map(|pull| pull.number);
    if let Some(number) = existing {
        repository.update(cx, |repository, cx| {
            repository.select(Selection::PullRequest(number), cx)
        });
        window.push_notification(
            Notification::info(format!(
                "Pull request #{number} already exists for {branch}"
            )),
            cx,
        );
        return;
    }
    let default_branch = github
        .read(cx)
        .default_branch()
        .map(str::to_string)
        .unwrap_or_else(|| "main".to_string());
    let mut bases: Vec<SharedString> = snapshot
        .remote_branches
        .iter()
        .filter(|remote_branch| {
            remote_branch.remote == remote.name
                && remote_branch.name != "HEAD"
                && remote_branch.name != branch
        })
        .map(|remote_branch| remote_branch.name.clone().into())
        .collect();
    if !bases.iter().any(|base| base.as_ref() == default_branch) {
        bases.insert(0, default_branch.clone().into());
    }
    let selected = bases
        .iter()
        .position(|base| base.as_ref() == default_branch)
        .unwrap_or_default();
    let base = cx.new(|cx| SelectState::new(bases, Some(IndexPath::new(selected)), window, cx));
    let summary = repository
        .read(cx)
        .history()
        .summary_of(local.oid)
        .map(|commit| commit.summary.clone())
        .unwrap_or_else(|| branch.replace(['-', '_', '/'], " "));
    let title = cx.new(|cx| InputState::new(window, cx).default_value(summary));
    let description = cx.new(|cx| {
        TextareaState::new(window, cx)
            .auto_grow(5, 12)
            .placeholder("Description (optional)")
    });
    let draft = cx.new(|_| false);
    #[cfg(feature = "chatgpt-plan-preview")]
    let ai = cx.new(|_| ai_pr::DraftPanel::default());
    let focused = Rc::new(std::cell::Cell::new(false));
    let branch: SharedString = branch.into();
    window.open_dialog(cx, move |dialog, window, cx| {
        focus_once(&focused, &title, window, cx);
        let is_draft = *draft.read(cx);
        let toggle = draft.clone();
        #[cfg(feature = "chatgpt-plan-preview")]
        let (controls, blocked) = {
            let selected_base = base.read(cx).selected_value().cloned();
            let blocked = ai.read(cx).block_create(selected_base.as_ref());
            let fields = ai_pr::Fields {
                title: title.clone(),
                description: description.clone(),
            };
            let selection = ai_pr::BranchSelection {
                repository: repository.clone(),
                remote: remote.name.clone(),
                base: selected_base,
                branch: branch.clone(),
            };
            (Some(ai_pr::render(&ai, fields, selection, cx)), blocked)
        };
        #[cfg(not(feature = "chatgpt-plan-preview"))]
        let (controls, blocked) = (None::<AnyElement>, false);
        let ok = (
            repository.clone(),
            github.clone(),
            title.clone(),
            description.clone(),
            base.clone(),
            draft.clone(),
            branch.clone(),
            local.clone(),
            remote.clone(),
        );
        let dialog = dialog
            .title("Create Pull Request")
            .w(px(540.))
            .child(
                v_flex()
                    .gap_3()
                    .child(
                        h_flex()
                            .gap_2()
                            .text_sm()
                            .child(branch_pill(&branch, cx))
                            .child(Icon::new(IconName::ArrowRight).xsmall())
                            .child(
                                div()
                                    .w(px(220.))
                                    .child(Select::new(&base).id("pull-request-base")),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(format!("on {}", remote.slug)),
                            ),
                    )
                    .child(Input::new(&title).id("pull-request-title"))
                    .child(Textarea::new(&description))
                    .children(controls)
                    .child(
                        Checkbox::new("pull-request-draft")
                            .label("Create as draft")
                            .checked(is_draft)
                            .on_change(move |checked: &bool, _, cx| {
                                let checked = *checked;
                                toggle.update(cx, |value, cx| {
                                    *value = checked;
                                    cx.notify();
                                });
                            }),
                    ),
            )
            .footer(
                DialogFooter::new()
                    .child(
                        DialogClose::new()
                            .child(Button::new("dialog-cancel").outline().label("Cancel")),
                    )
                    .child(
                        DialogAction::new().child(
                            Button::new("dialog-ok")
                                .primary()
                                .label("Create Pull Request")
                                .disabled(blocked),
                        ),
                    ),
            );
        #[cfg(feature = "chatgpt-plan-preview")]
        let dialog = {
            let ai_close = ai.clone();
            dialog.on_close(move |_, _, cx| ai_close.update(cx, |state, _| state.cancel()))
        };
        #[cfg(feature = "chatgpt-plan-preview")]
        let ai_ok = ai.clone();
        dialog.on_ok(move |_, window, cx| {
            #[cfg(not(feature = "chatgpt-plan-preview"))]
            let _ = window;
            let (repository, github, title, description, base, draft, branch, local, remote) =
                ok.clone();
            let title = title.read(cx).value().trim().to_string();
            let Some(base) = base.read(cx).selected_value().cloned() else {
                return false;
            };
            if title.is_empty() {
                return false;
            }
            #[cfg(feature = "chatgpt-plan-preview")]
            let local = {
                let workdir = repository.read(cx).workdir().to_path_buf();
                let latest = ai_ok.update(cx, |state, cx| {
                    let latest = state.fresh_local(&workdir, &remote.name, &base, &branch);
                    if latest.is_err() {
                        cx.notify();
                    }
                    latest
                });
                match latest {
                    Ok(Some(local)) => local,
                    Ok(None) => local,
                    Err(error) => {
                        notify_error(error, window, cx);
                        return false;
                    }
                }
            };
            let upstream = local
                .upstream
                .as_ref()
                .filter(|upstream| upstream.remote == remote.name);
            let head =
                upstream.map_or_else(|| branch.to_string(), |upstream| upstream.branch.clone());
            let push = match upstream {
                Some(upstream) if upstream.ahead == 0 => None,
                Some(upstream) => Some(Operation::Push {
                    remote: remote.name.clone(),
                    local_branch: branch.to_string(),
                    remote_branch: upstream.branch.clone(),
                    set_upstream: false,
                    expected_local: None,
                }),
                None => Some(Operation::Push {
                    remote: remote.name.clone(),
                    local_branch: branch.to_string(),
                    remote_branch: branch.to_string(),
                    set_upstream: true,
                    expected_local: None,
                }),
            };
            let pull_request = NewPullRequest {
                title,
                head,
                base: base.to_string(),
                body: description.read(cx).value().to_string(),
                draft: *draft.read(cx),
            };
            match push {
                None => github.update(cx, |github, cx| {
                    github.create_pull_request(pull_request, cx)
                }),
                Some(push) => repository.update(cx, |repository, cx| {
                    repository.run_then(push, cx, move |_, succeeded, cx| {
                        if succeeded {
                            github.update(cx, |github, cx| {
                                github.create_pull_request(pull_request, cx)
                            });
                        }
                    })
                }),
            }
            true
        })
    });
}

fn same_repo(pull: &PullRequest, full_name: &str) -> bool {
    pull.head
        .repo
        .as_ref()
        .is_some_and(|repo| repo.full_name.eq_ignore_ascii_case(full_name))
}
