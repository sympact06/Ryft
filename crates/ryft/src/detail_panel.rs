use std::{ops::Range, path::Path, sync::Arc};

use chrono::{Local, TimeZone as _};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IconName, Selectable as _, Sizable as _, StyledExt as _,
    WindowExt as _,
    button::{Button, ButtonGroup, ButtonVariant, ButtonVariants as _},
    checkbox::Checkbox,
    h_flex,
    input::{Input, InputEvent, InputState, Textarea, TextareaState},
    label::Label,
    list::ListItem,
    menu::ContextMenuExt as _,
    notification::Notification,
    resizable_panel,
    scroll::{ScrollableElement as _, Scrollbar},
    spinner::Spinner,
    v_flex, v_resizable,
};
use gpui_kit::{
    AnyElement, App, AppContext as _, ClickEvent, ClipboardItem, Context, Entity, FocusHandle,
    Hsla, InteractiveElement as _, IntoElement, KeyBinding, ParentElement as _, Render,
    SharedString, Styled as _, Subscription, Task, UniformListScrollHandle, Window, div,
    prelude::FluentBuilder as _, px, uniform_list,
};
use ryft_config::{AppState, Profile};
use ryft_git::{
    ChangeKind, ChangedFile, CommitDetails, CommitSummary, CompareDetails, CompareMode, HeadState,
    Oid, Operation, RepoSnapshot, SequenceKind, SequenceState, StatusEntry, load_commit_details,
};

use crate::{
    ResultExt as _, dialogs, external_tools, git_helpers,
    github::GitHubRepository,
    github_view,
    graph_view::{self, render_ref_pills},
    keyed_id, profile,
    repository::{FileSource, OpenFile, Repository, RepositoryEvent, Selection, short_sha},
    signing_view, ui,
    workspace::{AppServices, color_dot},
};

const FILE_ROW_HEIGHT: f32 = 26.;

gpui_kit::actions!(ryft, [CommitChanges]);

#[derive(Clone, PartialEq, Debug, gpui_kit::Action)]
#[action(namespace = ryft, no_json)]
pub struct StageFile {
    pub path: SharedString,
}

#[derive(Clone, PartialEq, Debug, gpui_kit::Action)]
#[action(namespace = ryft, no_json)]
pub struct UnstageFile {
    pub path: SharedString,
}

#[derive(Clone, PartialEq, Debug, gpui_kit::Action)]
#[action(namespace = ryft, no_json)]
pub struct DiscardFile {
    pub path: SharedString,
}

#[derive(Clone, PartialEq, Debug, gpui_kit::Action)]
#[action(namespace = ryft, no_json)]
pub struct OpenWorkingFile {
    pub path: SharedString,
}

#[derive(Clone, PartialEq, Debug, gpui_kit::Action)]
#[action(namespace = ryft, no_json)]
pub struct RevealWorkingFile {
    pub path: SharedString,
}

#[derive(Clone, PartialEq, Debug, gpui_kit::Action)]
#[action(namespace = ryft, no_json)]
pub struct CopyWorkingPath {
    pub path: SharedString,
}

#[derive(Clone, PartialEq, Debug, gpui_kit::Action)]
#[action(namespace = ryft, no_json)]
pub struct IgnoreWorkingPath {
    pub pattern: SharedString,
}

/// Opens a terminal in the folder of `path`, or in `path` when it is a
/// folder (ends in `/`).
#[derive(Clone, PartialEq, Debug, gpui_kit::Action)]
#[action(namespace = ryft, no_json)]
pub struct OpenWorkingTerminal {
    pub path: SharedString,
}

#[derive(Clone, PartialEq, Debug, gpui_kit::Action)]
#[action(namespace = ryft, no_json)]
pub struct OpenWorkingDiffTool {
    pub path: SharedString,
    pub staged: bool,
}

pub fn init(cx: &mut App) {
    cx.bind_keys([KeyBinding::new(
        if cx.platform_info().is_mac() {
            "cmd-enter"
        } else {
            "ctrl-enter"
        },
        CommitChanges,
        Some("CommitComposer"),
    )]);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Section {
    Unstaged,
    Staged,
    Conflicted,
}

impl Section {
    fn title(self) -> &'static str {
        match self {
            Section::Unstaged => "UNSTAGED FILES",
            Section::Staged => "STAGED FILES",
            Section::Conflicted => "CONFLICTS",
        }
    }

    fn list_id(self) -> &'static str {
        match self {
            Section::Unstaged => "unstaged-files",
            Section::Staged => "staged-files",
            Section::Conflicted => "conflicted-files",
        }
    }

    fn row_id(self) -> &'static str {
        match self {
            Section::Unstaged => "unstaged-row",
            Section::Staged => "staged-row",
            Section::Conflicted => "conflicted-row",
        }
    }

    fn source(self) -> FileSource {
        match self {
            Section::Unstaged => FileSource::Unstaged,
            Section::Staged => FileSource::Staged,
            Section::Conflicted => FileSource::Conflict,
        }
    }
}

pub struct DetailPanel {
    repository: Entity<Repository>,
    github: Entity<GitHubRepository>,
    focus_handle: FocusHandle,
    files_scroll: UniformListScrollHandle,
    unstaged_scroll: UniformListScrollHandle,
    staged_scroll: UniformListScrollHandle,
    conflicted_scroll: UniformListScrollHandle,
    summary: Entity<InputState>,
    description: Entity<TextareaState>,
    #[cfg(feature = "chatgpt-plan-preview")]
    ai_draft: Entity<crate::ai::DraftAction>,
    amend: bool,
    stashed_message: Option<(String, String)>,
    pending_commit: bool,
    merge_prefilled: bool,
    message_task: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl DetailPanel {
    pub fn new(
        repository: Entity<Repository>,
        github: Entity<GitHubRepository>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let summary = cx.new(|cx| InputState::new(window, cx).placeholder("Summary (required)"));
        let description = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(3, 10)
                .placeholder("Description")
        });
        let subscriptions = vec![
            cx.observe(&repository, |_, _, cx| cx.notify()),
            cx.observe(&github, |_, _, cx| cx.notify()),
            cx.subscribe_in(&repository, window, |this, _, event, window, cx| {
                this.on_repository_event(event, window, cx)
            }),
            cx.subscribe_in(
                &summary,
                window,
                |this, _, event: &InputEvent, window, cx| match event {
                    InputEvent::PressEnter {
                        secondary: true, ..
                    } => this.commit(window, cx),
                    InputEvent::Change => cx.notify(),
                    _ => {}
                },
            ),
            cx.subscribe_in(
                &description,
                window,
                |this, _, event: &InputEvent, window, cx| {
                    if let InputEvent::PressEnter {
                        secondary: true, ..
                    } = event
                    {
                        this.commit(window, cx)
                    }
                },
            ),
        ];
        Self {
            repository,
            github,
            focus_handle: cx.focus_handle().tab_stop(true),
            files_scroll: UniformListScrollHandle::new(),
            unstaged_scroll: UniformListScrollHandle::new(),
            staged_scroll: UniformListScrollHandle::new(),
            conflicted_scroll: UniformListScrollHandle::new(),
            summary,
            description,
            #[cfg(feature = "chatgpt-plan-preview")]
            ai_draft: cx.new(|_| crate::ai::DraftAction::default()),
            amend: false,
            stashed_message: None,
            pending_commit: false,
            merge_prefilled: false,
            message_task: Task::ready(()),
            _subscriptions: subscriptions,
        }
    }

    pub fn focus_handle(&self) -> &FocusHandle {
        &self.focus_handle
    }

    fn render_commit(
        &self,
        details: Arc<CommitDetails>,
        source: FileSource,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let repository = self.repository.read(cx);
        let signature_row = signing_view::render_signature_row(
            &details,
            match source {
                FileSource::Commit(_) => repository.signature(details.oid),
                _ => None,
            },
            self.github.read(cx).verification(details.oid),
            &AppServices::global(cx).active_profile().author_email,
            cx,
        );
        let labels = repository
            .snapshot()
            .and_then(|snapshot| snapshot.labels_by_oid.get(&details.oid))
            .cloned()
            .unwrap_or_default();
        let oid_text: SharedString = details.oid.to_string().into();
        let body_lines: Vec<String> = details.body.lines().map(str::to_string).collect();
        let is_merge = details.parents.len() > 1;

        let header = v_flex()
            .flex_none()
            .gap_3()
            .p_4()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                div()
                    .text_base()
                    .font_semibold()
                    .child(if details.summary.is_empty() {
                        "(No message)".to_string()
                    } else {
                        details.summary.clone()
                    }),
            )
            .when(!body_lines.is_empty(), |this| {
                this.child(
                    div()
                        .id("commit-body")
                        .max_h(px(160.))
                        .overflow_y_scrollbar()
                        .child(
                            v_flex()
                                .text_sm()
                                .text_color(cx.theme().muted_foreground)
                                .children(
                                    body_lines
                                        .into_iter()
                                        .map(|line| div().min_h(px(16.)).child(line)),
                                ),
                        ),
                )
            })
            .when(!labels.is_empty(), |this| {
                this.child(render_ref_pills(&labels, None, None, cx))
            })
            .child(
                h_flex()
                    .gap_3()
                    .child(graph_view::avatar(
                        &details.author.name,
                        &details.author.email,
                        px(36.),
                        cx,
                    ))
                    .child(
                        v_flex()
                            .min_w_0()
                            .child(
                                div()
                                    .text_sm()
                                    .font_semibold()
                                    .truncate()
                                    .child(details.author.name.clone()),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .truncate()
                                    .child(details.author.email.clone()),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(absolute_date(details.author.time)),
                            ),
                    ),
            )
            .when(details.committer != details.author, |this| {
                this.child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(format!(
                            "Committed by {} · {}",
                            details.committer.name,
                            absolute_date(details.committer.time)
                        )),
                )
            })
            .children(signature_row)
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        // A 64-character SHA-256 ID can be wider than the
                        // panel; it ends in “…” and Copy SHA stays in view.
                        div()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .font_family(cx.theme().mono_font_family.clone())
                            .text_color(cx.theme().muted_foreground)
                            .child(oid_text.clone()),
                    )
                    .child(
                        Button::new("copy-sha")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Copy)
                            .tooltip("Copy SHA")
                            .on_click(move |_, window, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(
                                    oid_text.to_string(),
                                ));
                                window.push_notification("SHA copied", cx);
                            }),
                    ),
            )
            .when(!details.parents.is_empty(), |this| {
                this.child(
                    h_flex()
                        .gap_1()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(if details.parents.len() == 1 {
                            "Parent"
                        } else {
                            "Parents"
                        })
                        .children(details.parents.iter().map(|parent| {
                            let parent = *parent;
                            Button::new(keyed_id("parent", parent.to_string()))
                                .ghost()
                                .xsmall()
                                .label(short_sha(parent))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.repository.update(cx, |repository, cx| {
                                        repository.select(Selection::Commit(parent), cx)
                                    });
                                }))
                        })),
                )
            })
            .when(is_merge, |this| {
                this.child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child("Showing changes against the first parent"),
                )
            });

        let [files_header, files_body] = self.render_file_list(
            Arc::new(details.files.clone()),
            source,
            "This commit has no file changes",
            cx,
        );
        v_flex()
            .size_full()
            .child(header)
            .child(files_header)
            .child(files_body)
            .into_any_element()
    }

    fn select_compare(&mut self, selection: Selection, cx: &mut Context<Self>) {
        self.repository
            .update(cx, |repository, cx| repository.select(selection, cx));
    }

    /// Switches between comparing the two commits directly and comparing from
    /// their merge base; `base` and `target` are the commits the user chose.
    fn render_compare_mode(
        &self,
        base: Oid,
        target: Oid,
        mode: CompareMode,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        ButtonGroup::new("compare-mode")
            .small()
            .outline()
            .child(
                Button::new("compare-mode-direct")
                    .label("Direct")
                    .selected(mode == CompareMode::Direct),
            )
            .child(
                Button::new("compare-mode-merge-base")
                    .label("From Merge Base")
                    .selected(mode == CompareMode::MergeBase),
            )
            .on_click(cx.listener(move |this, selected: &Vec<usize>, _, cx| {
                let mode = if selected.first() == Some(&1) {
                    CompareMode::MergeBase
                } else {
                    CompareMode::Direct
                };
                this.select_compare(Selection::Compare { base, target, mode }, cx);
            }))
            .into_any_element()
    }

    fn render_compare(
        &self,
        details: Arc<CompareDetails>,
        mode: CompareMode,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let base = details.base.oid;
        let target = details.target.oid;
        let mode_switch = self.render_compare_mode(base, target, mode, cx);
        let commit_row = |id: &'static str, label: &'static str, summary: &CommitSummary| {
            h_flex()
                .id(id)
                .gap_2()
                .min_w_0()
                .text_sm()
                .child(
                    div()
                        .w(px(72.))
                        .flex_none()
                        .text_color(cx.theme().muted_foreground)
                        .child(label),
                )
                .child(
                    div()
                        .flex_none()
                        .text_xs()
                        .font_family(cx.theme().mono_font_family.clone())
                        .text_color(cx.theme().muted_foreground)
                        .child(short_sha(summary.oid)),
                )
                .child(div().min_w_0().truncate().child(summary.summary.clone()))
        };
        let header = v_flex()
            .flex_none()
            .gap_2()
            .p_4()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                h_flex()
                    .gap_1()
                    .child(
                        div()
                            .flex_1()
                            .text_base()
                            .font_semibold()
                            .child("Comparing"),
                    )
                    .child(
                        Button::new("compare-swap")
                            .ghost()
                            .small()
                            .label("Swap")
                            .tooltip("Show the changes the other way round")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.select_compare(
                                    Selection::Compare {
                                        base: target,
                                        target: base,
                                        mode,
                                    },
                                    cx,
                                );
                            })),
                    )
                    .child(
                        Button::new("compare-close")
                            .ghost()
                            .small()
                            .label("Close")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.select_compare(Selection::Commit(target), cx);
                            })),
                    ),
            )
            .child(mode_switch)
            .child(commit_row("compare-base", "From", &details.base))
            .child(commit_row("compare-target", "To", &details.target))
            .when_some(details.merge_base.as_ref(), |this, merge_base| {
                this.child(commit_row("compare-merge-base", "Merge base", merge_base))
            });
        let [files_header, files_body] = self.render_file_list(
            Arc::new(details.files.clone()),
            FileSource::Compare {
                base: details.from().oid,
                target,
            },
            match mode {
                CompareMode::Direct => "The two commits have the same files",
                CompareMode::MergeBase => "No changes since the merge base",
            },
            cx,
        );
        v_flex()
            .size_full()
            .child(header)
            .child(files_header)
            .child(files_body)
            .into_any_element()
    }

    /// The header and the list of a commit's or a comparison's changed files.
    fn render_file_list(
        &self,
        files: Arc<Vec<ChangedFile>>,
        source: FileSource,
        empty_message: &'static str,
        cx: &mut Context<Self>,
    ) -> [AnyElement; 2] {
        let open_path = self
            .repository
            .read(cx)
            .open_file()
            .filter(|open| open.source == source)
            .map(|open| open.path.clone());
        let file_count = files.len();
        let (additions, deletions) = files.iter().fold((0, 0), |(added, deleted), file| {
            (added + file.additions, deleted + file.deletions)
        });
        let files_header = h_flex()
            .flex_none()
            .px_4()
            .py_2()
            .gap_2()
            .text_xs()
            .text_color(cx.theme().muted_foreground)
            .child(
                div()
                    .font_semibold()
                    .child(format!("{file_count} CHANGED FILES")),
            )
            .child(div().flex_1())
            .child(
                div()
                    .font_family(cx.theme().mono_font_family.clone())
                    .child(format!("+{additions} −{deletions}")),
            );

        let files_body = if file_count == 0 {
            div()
                .p_4()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child(empty_message)
                .into_any_element()
        } else {
            let entity = cx.entity().downgrade();
            div()
                .relative()
                .size_full()
                .child(
                    uniform_list(
                        "commit-files",
                        file_count,
                        move |range: Range<usize>, _, cx: &mut App| {
                            range
                                .map(|ix| {
                                    let file = &files[ix];
                                    let selected = open_path.as_deref() == Some(file.path.as_str());
                                    let path = file.path.clone();
                                    let entity = entity.clone();
                                    render_changed_file(file, selected, cx)
                                        .on_click(move |_, _, cx| {
                                            let path = path.clone();
                                            entity
                                                .update(cx, |this, cx| {
                                                    this.repository.update(cx, |repository, cx| {
                                                        repository.set_open_file(
                                                            Some(OpenFile {
                                                                source,
                                                                path,
                                                                force: false,
                                                            }),
                                                            cx,
                                                        )
                                                    })
                                                })
                                                .log_err();
                                        })
                                        .into_any_element()
                                })
                                .collect()
                        },
                    )
                    .track_scroll(&self.files_scroll)
                    .size_full(),
                )
                .child(Scrollbar::vertical(&self.files_scroll))
                .into_any_element()
        };
        [
            files_header.into_any_element(),
            div()
                .flex_1()
                .min_h_0()
                .child(files_body)
                .into_any_element(),
        ]
    }

    fn run(&mut self, operation: Operation, cx: &mut Context<Self>) {
        self.repository
            .update(cx, |repository, cx| repository.run(operation, cx));
    }

    fn open_working_file(&mut self, source: FileSource, path: String, cx: &mut Context<Self>) {
        self.repository.update(cx, |repository, cx| {
            repository.set_open_file(
                Some(OpenFile {
                    source,
                    path,
                    force: false,
                }),
                cx,
            )
        });
    }

    fn confirm_discard(&mut self, paths: Vec<String>, window: &mut Window, cx: &mut Context<Self>) {
        let status = self.repository.read(cx).status().clone();
        let (untracked, tracked): (Vec<String>, Vec<String>) =
            paths.into_iter().partition(|path| {
                status
                    .unstaged
                    .iter()
                    .any(|entry| entry.path == *path && entry.kind == ChangeKind::Untracked)
            });
        let count = tracked.len() + untracked.len();
        if count == 0 {
            return;
        }
        let repository = self.repository.clone();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let repository = repository.clone();
            let tracked = tracked.clone();
            let untracked = untracked.clone();
            alert
                .title(if count == 1 {
                    "Discard changes in 1 file?".to_string()
                } else {
                    format!("Discard changes in {count} files?")
                })
                .description(
                    "This removes your uncommitted changes and deletes untracked files. Repository → Undo brings them back.",
                )
                .confirm()
                .ok_text("Discard")
                .ok_variant(ButtonVariant::Danger)
                .cancel_text("Cancel")
                .on_ok(move |_, _, cx| {
                    let operation = Operation::Discard {
                        tracked: tracked.clone(),
                        untracked: untracked.clone(),
                    };
                    repository.update(cx, |repository, cx| repository.run(operation, cx));
                    true
                })
        });
    }

    fn message(&self, cx: &App) -> String {
        let summary = self.summary.read(cx).value().trim().to_string();
        let description = self.description.read(cx).value().trim().to_string();
        if description.is_empty() {
            summary
        } else {
            format!("{summary}\n\n{description}")
        }
    }

    fn can_commit(&self, cx: &App) -> bool {
        let repository = self.repository.read(cx);
        let has_summary = !self.summary.read(cx).value().trim().is_empty();
        let has_changes =
            !repository.status().staged.is_empty() || self.amend || self.is_merging(cx);
        let has_identity = cx
            .try_global::<AppServices>()
            .is_some_and(|services| services.active_profile().has_identity());
        has_summary && has_changes && has_identity && repository.operation().is_none()
    }

    fn is_merging(&self, cx: &App) -> bool {
        let repository = self.repository.read(cx);
        repository
            .snapshot()
            .is_some_and(|snapshot| snapshot.state == SequenceState::Merge)
            && repository.status().conflicted.is_empty()
    }

    fn commit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_commit(cx) {
            return;
        }
        if !self.amend {
            self.start_commit(cx);
            return;
        }
        let repository = self.repository.read(cx);
        let Some(snapshot) = repository.snapshot().cloned() else {
            return;
        };
        let Some(head) = snapshot.head_oid() else {
            return;
        };
        let head_summary = repository
            .history()
            .summary_of(head)
            .map(|commit| commit.summary.clone())
            .unwrap_or_default();
        let mut description = format!("This rewrites {} “{}”.", short_sha(head), head_summary);
        if snapshot.head_is_published
            && let Some(upstream) = snapshot.head_upstream()
        {
            description.push_str(&format!(
                " It is already on {}/{}; publishing the amended commit will require a force push.",
                upstream.remote, upstream.branch
            ));
        }
        let panel = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let panel = panel.clone();
            alert
                .title("Amend the last commit?")
                .description(description.clone())
                .confirm()
                .ok_text("Amend")
                .cancel_text("Cancel")
                .on_ok(move |_, _, cx| {
                    panel
                        .update(cx, |panel, cx| panel.start_commit(cx))
                        .log_err();
                    true
                })
        });
    }

    fn start_commit(&mut self, cx: &mut Context<Self>) {
        let message = self.message(cx);
        self.pending_commit = true;
        let operation = Operation::Commit {
            message,
            amend: self.amend,
        };
        self.run(operation, cx);
        cx.notify();
    }

    fn on_repository_event(
        &mut self,
        event: &RepositoryEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.pending_commit {
            return;
        }
        self.pending_commit = false;
        if matches!(event, RepositoryEvent::OperationSucceeded { .. }) {
            self.amend = false;
            self.stashed_message = None;
            self.merge_prefilled = false;
            self.set_message("", "", window, cx);
        }
        cx.notify();
    }

    fn set_message(
        &mut self,
        summary: &str,
        description: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let summary = summary.to_string();
        let description = description.to_string();
        self.summary
            .update(cx, |input, cx| input.set_value(summary, window, cx));
        self.description
            .update(cx, |input, cx| input.set_value(description, window, cx));
    }

    #[cfg(feature = "chatgpt-plan-preview")]
    fn can_draft_commit(&self, cx: &App) -> bool {
        let services = AppServices::global(cx);
        let repo = self.repository.read(cx);
        crate::ai_requests::Provider::active(cx).is_some()
            && !self.amend
            && repo.operation().is_none()
            && repo.selection() == Some(Selection::Wip)
            && repo
                .snapshot()
                .is_some_and(|snapshot| snapshot.state == SequenceState::Clean)
            && !repo.status().staged.is_empty()
            && repo.status().conflicted.is_empty()
            && services
                .workspace
                .as_ref()
                .and_then(|workspace| workspace.upgrade())
                .is_some_and(|workspace| workspace.read(cx).repository() == Some(&self.repository))
    }

    #[cfg(feature = "chatgpt-plan-preview")]
    pub(crate) fn draft_context(&self, cx: &App) -> Option<crate::ai::CommitContext> {
        if !self.can_draft_commit(cx) {
            return None;
        }
        Some(crate::ai::CommitContext {
            workdir: self.repository.read(cx).workdir().to_path_buf(),
            profile_id: AppServices::global(cx).active_profile().id.clone(),
            provider: crate::ai_requests::Provider::active(cx)?,
            fields: self.draft_fields(cx),
        })
    }

    #[cfg(feature = "chatgpt-plan-preview")]
    fn draft_fields(&self, cx: &App) -> (SharedString, SharedString) {
        (
            self.summary.read(cx).value(),
            self.description.read(cx).value(),
        )
    }

    #[cfg(feature = "chatgpt-plan-preview")]
    pub(crate) fn apply_commit_draft(
        &mut self,
        draft: &ryft_ai::DraftText,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_message(&draft.title, &draft.body, window, cx);
        cx.notify();
    }

    fn toggle_amend(&mut self, checked: bool, window: &mut Window, cx: &mut Context<Self>) {
        if checked == self.amend {
            return;
        }
        self.amend = checked;
        if !checked {
            if let Some((summary, description)) = self.stashed_message.take() {
                self.set_message(&summary, &description, window, cx);
            }
            cx.notify();
            return;
        }
        self.stashed_message = Some((
            self.summary.read(cx).value().to_string(),
            self.description.read(cx).value().to_string(),
        ));
        let repository = self.repository.read(cx);
        let Some(head) = repository
            .snapshot()
            .and_then(|snapshot| snapshot.head_oid())
        else {
            cx.notify();
            return;
        };
        let workdir = repository.workdir().to_path_buf();
        let task = cx.background_spawn(async move { load_commit_details(&workdir, head) });
        self.message_task = cx.spawn_in(window, async move |this, cx| {
            let details = task.await;
            this.update_in(cx, |this, window, cx| match details {
                Ok(details) if this.amend => {
                    this.set_message(&details.summary, &details.body, window, cx);
                    cx.notify();
                }
                Ok(_) => {}
                Err(error) => window.push_notification(
                    Notification::error(error.to_string()).title("Couldn't read the last commit"),
                    cx,
                ),
            })
            .log_err();
        });
        cx.notify();
    }

    fn prefill_merge_message(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let merging = self.is_merging(cx);
        if !merging {
            self.merge_prefilled = false;
            return;
        }
        if self.merge_prefilled || !self.summary.read(cx).value().is_empty() {
            return;
        }
        self.merge_prefilled = true;
        let path = self
            .repository
            .read(cx)
            .location()
            .git_dir
            .join("MERGE_MSG");
        let task = cx.background_spawn(async move { std::fs::read_to_string(path) });
        self.message_task = cx.spawn_in(window, async move |this, cx| {
            let Ok(text) = task.await else {
                return;
            };
            let lines: Vec<&str> = text.lines().filter(|line| !line.starts_with('#')).collect();
            let summary = lines.first().copied().unwrap_or_default().to_string();
            let description = lines
                .get(1..)
                .unwrap_or_default()
                .join("\n")
                .trim()
                .to_string();
            this.update_in(cx, |this, window, cx| {
                if this.summary.read(cx).value().is_empty() {
                    this.set_message(&summary, &description, window, cx);
                }
            })
            .log_err();
        });
    }

    fn render_wip(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        self.prefill_merge_message(window, cx);
        let repository = self.repository.read(cx);
        let status = repository.status().clone();
        let snapshot = repository.snapshot().cloned();
        let title: SharedString = match snapshot.as_ref().map(|snapshot| &snapshot.head) {
            Some(HeadState::Branch { name, .. }) | Some(HeadState::Unborn { name }) => {
                format!("Changes on {name}").into()
            }
            Some(HeadState::Detached { oid }) => {
                format!("Detached HEAD at {}", short_sha(*oid)).into()
            }
            None => "Working Changes".into(),
        };
        let profile = cx
            .try_global::<AppServices>()
            .map(|services| services.active_profile().clone())
            .unwrap_or_default();
        let identity_line: SharedString = if profile.has_identity() {
            format!(
                "Committing as {} <{}>",
                profile.author_name, profile.author_email
            )
            .into()
        } else {
            "Set your name and email in Settings → Profiles".into()
        };
        let has_conflicts = !status.conflicted.is_empty();
        v_flex()
            .size_full()
            .child(
                v_flex()
                    .flex_none()
                    .gap_1()
                    .px_4()
                    .py_3()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .child(div().text_base().font_semibold().child(title))
                    .child(
                        h_flex()
                            .gap_1p5()
                            .text_xs()
                            .text_color(if profile.has_identity() {
                                cx.theme().muted_foreground
                            } else {
                                cx.theme().warning
                            })
                            .child(Label::new(identity_line).min_w_0().truncate())
                            .child("·")
                            .child(color_dot(profile.color))
                            .child(profile.name.clone()),
                    ),
            )
            .children(self.render_sequence_banner(snapshot.as_deref(), status.conflicted.len(), cx))
            .children(self.render_identity_banner(snapshot.as_deref(), &profile, cx))
            .child(
                div().flex_1().min_h_0().child(
                    v_resizable("wip-sections")
                        .child(
                            resizable_panel()
                                .visible(has_conflicts)
                                .size_range(px(80.)..px(2000.))
                                .child(self.render_section(
                                    Section::Conflicted,
                                    status.conflicted.clone(),
                                    cx,
                                )),
                        )
                        .child(resizable_panel().size_range(px(80.)..px(2000.)).child(
                            self.render_section(Section::Unstaged, status.unstaged.clone(), cx),
                        ))
                        .child(resizable_panel().size_range(px(80.)..px(2000.)).child(
                            self.render_section(Section::Staged, status.staged.clone(), cx),
                        )),
                ),
            )
            .child(self.render_composer(snapshot, status.staged.len(), cx))
            .into_any_element()
    }

    /// Warns when commits made outside Ryft would use a different identity
    /// than the active profile, unless dismissed for this repository and profile.
    fn render_identity_banner(
        &self,
        snapshot: Option<&RepoSnapshot>,
        profile: &Profile,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let snapshot = snapshot?;
        if !profile::identity_mismatch(snapshot, profile) {
            return None;
        }
        let workdir = self.repository.read(cx).workdir().to_path_buf();
        let key = AppState::banner_key(&workdir, &profile.id);
        if AppServices::global(cx)
            .state
            .dismissed_identity_banners
            .contains(&key)
        {
            return None;
        }
        let repository_identity = snapshot.identity.as_ref().map_or_else(
            || "“(not set)”".to_string(),
            |identity| format!("{} <{}>", identity.name, identity.email),
        );
        let text = format!(
            "This repository commits as {repository_identity} outside Ryft. Profile “{}” uses {} <{}>.",
            profile.name, profile.author_name, profile.author_email
        );
        let warning = cx.theme().warning;
        Some(
            v_flex()
                .flex_none()
                .gap_2()
                .mx_3()
                .mt_3()
                .p_3()
                .rounded(cx.theme().radius)
                .border_1()
                .border_color(warning.opacity(0.5))
                .bg(warning.opacity(0.08))
                .child(
                    h_flex()
                        .gap_2()
                        .items_start()
                        .child(
                            gpui_kit::component::Icon::new(
                                gpui_kit::assets::IconName::TriangleAlert,
                            )
                            .small()
                            .text_color(warning),
                        )
                        .child(div().flex_1().min_w_0().text_xs().child(text)),
                )
                .child(
                    h_flex()
                        .gap_2()
                        .justify_end()
                        .child(
                            Button::new("identity-dismiss")
                                .ghost()
                                .xsmall()
                                .label("Dismiss")
                                .on_click(move |_, _, cx| {
                                    let key = key.clone();
                                    AppServices::update_state(cx, |state| {
                                        state.dismissed_identity_banners.insert(key);
                                    })
                                }),
                        )
                        .child(
                            Button::new("identity-apply")
                                .primary()
                                .xsmall()
                                .label("Apply to Repository")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    dialogs::confirm_apply_identity(
                                        this.repository.clone(),
                                        window,
                                        cx,
                                    )
                                })),
                        ),
                )
                .into_any_element(),
        )
    }

    /// Continue / Skip / Abort for a merge, rebase, cherry-pick or revert that
    /// stopped, typically on conflicts.
    fn render_sequence_banner(
        &self,
        snapshot: Option<&RepoSnapshot>,
        conflicts: usize,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let kind = match &snapshot?.state {
            SequenceState::Clean => return None,
            SequenceState::Merge => SequenceKind::Merge,
            SequenceState::Rebase => SequenceKind::Rebase,
            SequenceState::CherryPick => SequenceKind::CherryPick,
            SequenceState::Revert => SequenceKind::Revert,
            SequenceState::Other(state) => {
                return Some(
                    div()
                        .flex_none()
                        .mx_3()
                        .mt_3()
                        .p_3()
                        .rounded(cx.theme().radius)
                        .border_1()
                        .border_color(cx.theme().warning.opacity(0.5))
                        .text_xs()
                        .child(format!(
                            "The repository is in the middle of {state}. Finish it in a terminal."
                        ))
                        .into_any_element(),
                );
            }
        };
        let conflict_text = match conflicts {
            1 => "1 conflicted file".to_string(),
            count => format!("{count} conflicted files"),
        };
        let running = self.repository.read(cx).operation().is_some();
        Some(
            v_flex()
                .flex_none()
                .gap_2()
                .mx_3()
                .mt_3()
                .p_3()
                .rounded(cx.theme().radius)
                .border_1()
                .border_color(cx.theme().warning.opacity(0.5))
                .bg(cx.theme().warning.opacity(0.08))
                .child(
                    div()
                        .text_sm()
                        .font_semibold()
                        .child(format!("{} in progress · {conflict_text}", kind.label())),
                )
                .child(
                    h_flex()
                        .gap_2()
                        .justify_end()
                        .child(
                            Button::new("sequence-abort")
                                .ghost()
                                .xsmall()
                                .label("Abort…")
                                .disabled(running)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    dialogs::confirm_abort(
                                        this.repository.clone(),
                                        kind,
                                        window,
                                        cx,
                                    )
                                })),
                        )
                        // Git can't skip a merge; a cherry-pick or revert
                        // of several commits can stop on one that is empty.
                        .when(kind != SequenceKind::Merge, |this| {
                            this.child(
                                Button::new("sequence-skip")
                                    .outline()
                                    .xsmall()
                                    .label("Skip")
                                    .disabled(running)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.repository.update(cx, |repository, cx| {
                                            repository.run(Operation::Skip(kind), cx)
                                        })
                                    })),
                            )
                        })
                        .child(
                            Button::new("sequence-continue")
                                .primary()
                                .xsmall()
                                .label("Continue")
                                .disabled(conflicts > 0 || running)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    let helpers = AppServices::global(cx)
                                        .helper_program
                                        .as_deref()
                                        .map(git_helpers::helper_commands);
                                    this.repository.update(cx, |repository, cx| {
                                        repository.run(Operation::Continue(kind, helpers), cx)
                                    })
                                })),
                        ),
                )
                .into_any_element(),
        )
    }

    fn render_section(
        &self,
        section: Section,
        entries: Vec<StatusEntry>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let count = entries.len();
        let entries = Arc::new(entries);
        let open = self.repository.read(cx).open_file().cloned();
        let header_action = match section {
            Section::Unstaged => Some(
                Button::new("stage-all")
                    .xsmall()
                    .ghost()
                    .label("Stage All")
                    .disabled(count == 0)
                    .on_click(cx.listener(|this, _, _, cx| this.run(Operation::StageAll, cx))),
            ),
            Section::Staged => Some(
                Button::new("unstage-all")
                    .xsmall()
                    .ghost()
                    .label("Unstage All")
                    .disabled(count == 0)
                    .on_click(cx.listener(|this, _, _, cx| this.run(Operation::UnstageAll, cx))),
            ),
            Section::Conflicted => None,
        };
        let scroll = match section {
            Section::Unstaged => self.unstaged_scroll.clone(),
            Section::Staged => self.staged_scroll.clone(),
            Section::Conflicted => self.conflicted_scroll.clone(),
        };
        let focus = self.focus_handle.clone();
        v_flex()
            .size_full()
            .child(
                h_flex()
                    .flex_none()
                    .h_8()
                    .px_4()
                    .gap_2()
                    .bg(cx.theme().list_head)
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(div().font_semibold().child(section.title()))
                    .child(count.to_string())
                    .child(div().flex_1())
                    .children(header_action),
            )
            .child(if count == 0 {
                div()
                    .px_4()
                    .py_2()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child("No changes")
                    .into_any_element()
            } else {
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .child(
                        uniform_list(
                            section.list_id(),
                            count,
                            cx.processor(move |this, range: Range<usize>, _, cx| {
                                range
                                    .filter_map(|ix| entries.get(ix))
                                    .map(|entry| {
                                        this.render_working_file(
                                            section,
                                            entry,
                                            open.as_ref(),
                                            focus.clone(),
                                            cx,
                                        )
                                    })
                                    .collect::<Vec<_>>()
                            }),
                        )
                        .track_scroll(&scroll)
                        .size_full(),
                    )
                    .child(Scrollbar::vertical(&scroll))
                    .into_any_element()
            })
    }

    fn render_working_file(
        &self,
        section: Section,
        entry: &StatusEntry,
        open: Option<&OpenFile>,
        focus: FocusHandle,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let source = section.source();
        let path = entry.path.clone();
        let (name, directory) = split_path(&path);
        let selected = open.is_some_and(|open| open.source == source && open.path == path);
        let row_action = match section {
            Section::Unstaged => Some(
                Button::new(keyed_id("stage-file", path.clone()))
                    .xsmall()
                    .ghost()
                    .label("Stage")
                    .on_click(cx.listener({
                        let path = path.clone();
                        move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.run(Operation::Stage(vec![path.clone()]), cx)
                        }
                    })),
            ),
            Section::Staged => Some(
                Button::new(keyed_id("unstage-file", path.clone()))
                    .xsmall()
                    .ghost()
                    .label("Unstage")
                    .on_click(cx.listener({
                        let path = path.clone();
                        move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.run(Operation::Unstage(vec![path.clone()]), cx)
                        }
                    })),
            ),
            Section::Conflicted => None,
        };
        let menu_path: SharedString = path.clone().into();
        let untracked = section == Section::Unstaged && entry.kind == ChangeKind::Untracked;
        ListItem::new(keyed_id(section.row_id(), path.clone()))
            .selected(selected)
            .w_full()
            .h(px(FILE_ROW_HEIGHT))
            .px_4()
            .group("working-file")
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .text_sm()
                    .child(
                        div()
                            .w(px(12.))
                            .flex_none()
                            .text_xs()
                            .font_semibold()
                            .text_color(status_color(entry.kind, cx))
                            .child(entry.kind.letter()),
                    )
                    .child(div().flex_none().max_w(px(200.)).truncate().child(name))
                    .when(entry.lfs, |this| {
                        this.child(
                            div()
                                .flex_none()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child("LFS"),
                        )
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(directory),
                    )
                    .when_some(row_action, |this, action| {
                        this.child(
                            div()
                                .flex_none()
                                .opacity(0.)
                                .group_hover("working-file", |style| style.opacity(1.))
                                .child(action),
                        )
                    }),
            )
            .on_click(cx.listener({
                let path = path.clone();
                move |this, event: &ClickEvent, _, cx| {
                    if event.click_count() >= 2 {
                        match section {
                            Section::Unstaged => this.run(Operation::Stage(vec![path.clone()]), cx),
                            Section::Staged => this.run(Operation::Unstage(vec![path.clone()]), cx),
                            Section::Conflicted => {}
                        }
                    } else {
                        this.open_working_file(source, path.clone(), cx);
                    }
                }
            }))
            .context_menu(move |menu, window, cx| {
                let path = menu_path.clone();
                let menu = menu.action_context(focus.clone());
                let menu = match section {
                    Section::Unstaged => menu
                        .menu("Stage", Box::new(StageFile { path: path.clone() }))
                        .menu(
                            "Discard Changes…",
                            Box::new(DiscardFile { path: path.clone() }),
                        )
                        .when(untracked, |menu| {
                            let focus = focus.clone();
                            let path = path.clone();
                            menu.submenu("Add to .gitignore", window, cx, move |menu, _, _| {
                                ryft_git::ignore_patterns(&path).into_iter().fold(
                                    menu.action_context(focus.clone()),
                                    |menu, (label, pattern)| {
                                        menu.menu(
                                            label,
                                            Box::new(IgnoreWorkingPath {
                                                pattern: pattern.into(),
                                            }),
                                        )
                                    },
                                )
                            })
                        })
                        .separator(),
                    Section::Staged => menu
                        .menu("Unstage", Box::new(UnstageFile { path: path.clone() }))
                        .separator(),
                    Section::Conflicted => menu,
                };
                menu.menu(
                    "Open File",
                    Box::new(OpenWorkingFile { path: path.clone() }),
                )
                .menu(
                    if cfg!(target_os = "macos") {
                        "Reveal in Finder"
                    } else {
                        "Reveal in File Manager"
                    },
                    Box::new(RevealWorkingFile { path: path.clone() }),
                )
                .menu(
                    "Copy Path",
                    Box::new(CopyWorkingPath { path: path.clone() }),
                )
                .menu(
                    "Open in Terminal",
                    Box::new(OpenWorkingTerminal { path: path.clone() }),
                )
                .when(section != Section::Conflicted, |menu| {
                    menu.menu(
                        "Open in Diff Tool",
                        Box::new(OpenWorkingDiffTool {
                            path: path.clone(),
                            staged: section == Section::Staged,
                        }),
                    )
                })
                .separator()
                .menu(
                    "File History",
                    Box::new(crate::InspectFile {
                        path: path.clone(),
                        blame: false,
                    }),
                )
                .menu("Blame", Box::new(crate::InspectFile { path, blame: true }))
            })
            .into_any_element()
    }

    fn render_composer(
        &self,
        snapshot: Option<Arc<ryft_git::RepoSnapshot>>,
        staged_count: usize,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let summary_length = self.summary.read(cx).value().chars().count();
        let detached = snapshot
            .as_ref()
            .is_some_and(|snapshot| matches!(snapshot.head, HeadState::Detached { .. }));
        let merging = self.is_merging(cx);
        let label: SharedString = if self.amend {
            "Amend Commit".into()
        } else if merging {
            "Commit Merge".into()
        } else if staged_count == 1 {
            "Commit 1 file".into()
        } else {
            format!("Commit {staged_count} files").into()
        };
        let busy = self.repository.read(cx).operation().is_some();
        let can_amend = snapshot
            .as_ref()
            .is_some_and(|snapshot| snapshot.head_oid().is_some());
        v_flex()
            .key_context("CommitComposer")
            .flex_none()
            .gap_2()
            .p_3()
            .border_t_1()
            .border_color(cx.theme().border)
            .when(detached, |this| {
                this.child(
                    h_flex()
                        .gap_2()
                        .text_xs()
                        .text_color(cx.theme().warning)
                        .child(
                            div()
                                .flex_1()
                                .child("Commits made here won't belong to a branch."),
                        )
                        .child(
                            Button::new("create-branch-here")
                                .xsmall()
                                .outline()
                                .label("Create Branch Here")
                                .on_click(|_, window, cx| {
                                    window.dispatch_action(Box::new(crate::NewBranch), cx)
                                }),
                        ),
                )
            })
            .child(
                Input::new(&self.summary).id("commit-summary").suffix(
                    div()
                        .text_xs()
                        .text_color(if summary_length > 72 {
                            cx.theme().warning
                        } else {
                            cx.theme().muted_foreground
                        })
                        .child(summary_length.to_string()),
                ),
            )
            .child(Textarea::new(&self.description))
            .children({
                #[cfg(feature = "chatgpt-plan-preview")]
                let actions = {
                    let can_generate = self.can_draft_commit(cx);
                    #[cfg(feature = "compose-commits-preview")]
                    let compose = {
                        let supported = AppServices::global(cx)
                            .git
                            .as_ref()
                            .is_some_and(ryft_git::GitCli::supports_compose);
                        Some(
                            Button::new("ai-compose-commits")
                                .ghost()
                                .small()
                                .label("Compose Commits…")
                                .disabled(!can_generate || !supported)
                                .when(!supported, |button| {
                                    button.tooltip("Requires Git 2.50 or newer")
                                })
                                .on_click(cx.listener(|panel, _, window, cx| {
                                    if let Some(context) = panel.draft_context(cx) {
                                        crate::commit_composer::open(
                                            panel.repository.clone(),
                                            context,
                                            window,
                                            cx,
                                        );
                                    }
                                })),
                        )
                    };
                    #[cfg(not(feature = "compose-commits-preview"))]
                    let compose = None;
                    crate::ai::action(&self.ai_draft, can_generate, compose, cx)
                };
                #[cfg(not(feature = "chatgpt-plan-preview"))]
                let actions = None::<AnyElement>;
                actions
            })
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Checkbox::new("amend-checkbox")
                            .label("Amend previous commit")
                            .checked(self.amend)
                            .disabled(!can_amend)
                            .on_change(cx.listener(|this, checked: &bool, window, cx| {
                                this.toggle_amend(*checked, window, cx)
                            })),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new("commit-button")
                            .primary()
                            .small()
                            .label(label)
                            .loading(busy && self.pending_commit)
                            .disabled(!self.can_commit(cx))
                            .tooltip_with_action("Commit", &CommitChanges, Some("CommitComposer"))
                            .on_click(cx.listener(|this, _, window, cx| this.commit(window, cx))),
                    ),
            )
    }
}

pub fn absolute_date(seconds: i64) -> String {
    Local
        .timestamp_opt(seconds, 0)
        .single()
        .map(|time| time.format("%a %-d %b %Y, %H:%M").to_string())
        .unwrap_or_default()
}

pub fn status_color(kind: ChangeKind, cx: &App) -> Hsla {
    let theme = cx.theme();
    match kind {
        ChangeKind::Modified | ChangeKind::Typechange => theme.warning,
        ChangeKind::Added | ChangeKind::Untracked => theme.success,
        ChangeKind::Deleted | ChangeKind::Conflicted => theme.danger,
        ChangeKind::Renamed => theme.info,
    }
}

pub fn split_path(path: &str) -> (String, String) {
    match path.rsplit_once('/') {
        Some((directory, name)) => (name.to_string(), directory.to_string()),
        None => (path.to_string(), String::new()),
    }
}

pub(crate) fn render_changed_file(file: &ChangedFile, selected: bool, cx: &App) -> ListItem {
    let (name, directory) = split_path(&file.path);
    ListItem::new(keyed_id("commit-file", file.path.clone()))
        .selected(selected)
        .w_full()
        .h(px(FILE_ROW_HEIGHT))
        .px_4()
        .child(
            h_flex()
                .w_full()
                .gap_2()
                .text_sm()
                .child(
                    div()
                        .w(px(12.))
                        .flex_none()
                        .text_xs()
                        .font_semibold()
                        .text_color(status_color(file.kind, cx))
                        .child(file.kind.letter()),
                )
                .child(div().flex_none().max_w(px(220.)).truncate().child(name))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(directory),
                )
                .child(
                    div()
                        .flex_none()
                        .text_xs()
                        .font_family(cx.theme().mono_font_family.clone())
                        .text_color(cx.theme().muted_foreground)
                        .child(if file.binary {
                            "binary".to_string()
                        } else {
                            format!("+{} −{}", file.additions, file.deletions)
                        }),
                ),
        )
}

impl Render for DetailPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let repository = self.repository.read(cx);
        let selection = repository.selection();
        let details_state = repository.details();
        let content = match selection {
            None => ui::empty_state(
                gpui_kit::assets::IconName::GitCommitHorizontal,
                "No commit selected",
                "Select a commit in the graph to see its details.",
            )
            .into_any_element(),
            Some(Selection::Wip) => self.render_wip(window, cx),
            Some(Selection::PullRequest(number)) => {
                github_view::render_pull_request(&self.github, &self.repository, number, cx)
            }
            Some(Selection::WorkflowRun(run_id)) => {
                github_view::render_workflow_run(&self.github, &self.repository, run_id, cx)
            }
            Some(Selection::Issue(number)) => github_view::render_issue(&self.github, number, cx),
            Some(selection) => {
                let compare = match selection {
                    Selection::Compare { base, target, mode } => Some((base, target, mode)),
                    _ => None,
                };
                let error = if compare.is_some() {
                    repository.compare().error.clone()
                } else {
                    details_state.error.clone()
                };
                let compare_details = repository.compare().details.clone();
                if let Some(error) = error {
                    // A comparison from the merge base can fall back to a
                    // direct one, for example when there is no common ancestor.
                    let direct = compare.filter(|(_, _, mode)| *mode == CompareMode::MergeBase);
                    v_flex()
                        .size_full()
                        .items_center()
                        .justify_center()
                        .gap_3()
                        .child(div().font_semibold().child(if compare.is_some() {
                            "Couldn't compare these commits"
                        } else {
                            "Couldn't load this commit"
                        }))
                        .child(
                            div()
                                .text_sm()
                                .text_color(cx.theme().muted_foreground)
                                .child(error),
                        )
                        .child(
                            h_flex()
                                .gap_2()
                                .child(
                                    Button::new("details-retry")
                                        .outline()
                                        .label("Retry")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.repository.update(cx, |repository, cx| {
                                                repository.reload_details(cx)
                                            });
                                        })),
                                )
                                .when_some(direct, |this, (base, target, _)| {
                                    this.child(
                                        Button::new("compare-directly")
                                            .outline()
                                            .label("Compare Directly")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.select_compare(
                                                    Selection::Compare {
                                                        base,
                                                        target,
                                                        mode: CompareMode::Direct,
                                                    },
                                                    cx,
                                                );
                                            })),
                                    )
                                }),
                        )
                        .into_any_element()
                } else if let Some((_, _, mode)) = compare
                    && let Some(details) = compare_details
                {
                    self.render_compare(details, mode, cx)
                } else if compare.is_none()
                    && let Some(details) = details_state.details.clone()
                {
                    let source = match selection {
                        Selection::Stash { oid, .. } => FileSource::Stash(oid),
                        _ => FileSource::Commit(details.oid),
                    };
                    self.render_commit(details, source, cx)
                } else {
                    v_flex()
                        .size_full()
                        .items_center()
                        .justify_center()
                        .child(Spinner::new())
                        .into_any_element()
                }
            }
        };
        v_flex()
            .id("detail-panel")
            .key_context("DetailPanel")
            .track_focus(&self.focus_handle)
            .size_full()
            .min_w_0()
            .bg(cx.theme().background)
            .border_l_1()
            .border_color(cx.theme().border)
            .on_action(cx.listener(|this, _: &CommitChanges, window, cx| this.commit(window, cx)))
            .on_action(cx.listener(|this, action: &StageFile, _, cx| {
                this.run(Operation::Stage(vec![action.path.to_string()]), cx)
            }))
            .on_action(cx.listener(|this, action: &UnstageFile, _, cx| {
                this.run(Operation::Unstage(vec![action.path.to_string()]), cx)
            }))
            .on_action(cx.listener(|this, action: &DiscardFile, window, cx| {
                this.confirm_discard(vec![action.path.to_string()], window, cx)
            }))
            .on_action(cx.listener(|this, action: &OpenWorkingFile, _, cx| {
                let path = this
                    .repository
                    .read(cx)
                    .workdir()
                    .join(action.path.as_str());
                cx.open_with_system(&path);
            }))
            .on_action(cx.listener(|this, action: &RevealWorkingFile, _, cx| {
                let path = this
                    .repository
                    .read(cx)
                    .workdir()
                    .join(action.path.as_str());
                cx.reveal_path(&path);
            }))
            .on_action(cx.listener(|_, action: &CopyWorkingPath, _, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(action.path.to_string()));
            }))
            .on_action(cx.listener(|this, action: &IgnoreWorkingPath, _, cx| {
                this.run(
                    Operation::IgnorePath {
                        pattern: action.pattern.to_string(),
                    },
                    cx,
                )
            }))
            .on_action(
                cx.listener(|this, action: &OpenWorkingTerminal, window, cx| {
                    let workdir = this.repository.read(cx).workdir().to_path_buf();
                    let full = workdir.join(action.path.as_str());
                    let dir = if action.path.ends_with('/') {
                        full
                    } else {
                        full.parent().map_or(workdir, Path::to_path_buf)
                    };
                    external_tools::open_terminal(dir, window, cx);
                }),
            )
            .on_action(
                cx.listener(|this, action: &OpenWorkingDiffTool, window, cx| {
                    let source = if action.staged {
                        ryft_git::ToolSource::Staged
                    } else {
                        ryft_git::ToolSource::Unstaged
                    };
                    let repository = this.repository.clone();
                    external_tools::open_diff_tool(
                        &repository,
                        source,
                        action.path.to_string(),
                        window,
                        cx,
                    );
                }),
            )
            .child(content)
    }
}
