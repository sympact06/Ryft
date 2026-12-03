use std::{
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use chrono::{DateTime, Datelike as _, Local, TimeZone as _};
use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Sizable as _, StyledExt as _,
    button::Button,
    h_flex,
    input::{Input, InputEvent, InputState},
    list::ListItem,
    menu::{ContextMenuExt as _, PopupMenu},
    scroll::Scrollbar,
    v_flex,
};
use gpui_kit::{
    Action, AnyElement, App, AppContext as _, Bounds, ClickEvent, ContentMask, Context, Entity,
    EventEmitter, FocusHandle, Hsla, InteractiveElement as _, IntoElement, KeyBinding,
    ParentElement as _, PathBuilder, Pixels, Render, ScrollStrategy, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Task, TestSupportExt as _,
    UniformListScrollHandle, Window, canvas, div, fill, point, prelude::FluentBuilder as _, px,
    size, uniform_list,
};
use ryft_git::{CompareMode, RefKind, RefLabel, RepoSnapshot, ResetMode, search_commits};
use ryft_graph::{GraphRow, Half};

use crate::{
    CheckoutBranch, CheckoutCommit, CheckoutRemoteBranch, CherryPickCommit, CommitEdit,
    CommitsEdit, CopyText, CreateTagAt, DropBranch, EditCommit, EditCommits, InteractiveRebaseFrom,
    NewBranchAt, ResetTo, ResultExt as _, RevertCommit,
    github::GitHubRepository,
    github_view, keyed_id,
    repository::{Repository, RowContent, Selection, short_sha},
    signing::signature_badge,
    signing_view,
    theme::{LANE_COLORS, lane_color},
};

fn commit_menu(
    menu: PopupMenu,
    focus: FocusHandle,
    oid: &SharedString,
    label: &SharedString,
    message: &SharedString,
    is_head: bool,
    parent_count: usize,
) -> PopupMenu {
    let edit = |edit| {
        Box::new(EditCommit {
            oid: oid.clone(),
            edit,
        })
    };
    let not_editable = parent_count != 1;
    menu.action_context(focus)
        .menu(
            "Create Branch Here…",
            Box::new(NewBranchAt {
                reference: oid.clone(),
                label: label.clone(),
            }),
        )
        .menu(
            "Create Tag Here…",
            Box::new(CreateTagAt { oid: oid.clone() }),
        )
        .menu(
            "Checkout (detached)",
            Box::new(CheckoutCommit { oid: oid.clone() }),
        )
        .separator()
        .menu(
            "Reset to Here (Soft)",
            Box::new(ResetTo {
                oid: oid.clone(),
                mode: ResetMode::Soft,
            }),
        )
        .menu(
            "Reset to Here (Mixed)",
            Box::new(ResetTo {
                oid: oid.clone(),
                mode: ResetMode::Mixed,
            }),
        )
        .menu(
            "Reset to Here (Hard)…",
            Box::new(ResetTo {
                oid: oid.clone(),
                mode: ResetMode::Hard,
            }),
        )
        .separator()
        .menu(
            "Cherry-pick Commit",
            Box::new(CherryPickCommit { oid: oid.clone() }),
        )
        .menu("Revert Commit", Box::new(RevertCommit { oid: oid.clone() }))
        .menu_with_disabled(
            "Interactive Rebase from Here…",
            Box::new(InteractiveRebaseFrom { oid: oid.clone() }),
            is_head,
        )
        .menu_with_disabled("Reword…", edit(CommitEdit::Reword), not_editable)
        .menu_with_disabled(
            "Squash into Parent…",
            edit(CommitEdit::Squash),
            not_editable,
        )
        .menu_with_disabled("Fixup into Parent…", edit(CommitEdit::Fixup), not_editable)
        .menu_with_disabled("Drop Commit…", edit(CommitEdit::Drop), not_editable)
        .menu_with_disabled(
            "Reorder Commit…",
            Box::new(EditCommits {
                oids: vec![oid.clone()],
                edit: CommitsEdit::Reorder,
            }),
            not_editable,
        )
        .separator()
        .menu("Copy SHA", Box::new(CopyText { text: oid.clone() }))
        .menu(
            "Copy Message",
            Box::new(CopyText {
                text: message.clone(),
            }),
        )
}

/// The menu of a row in a selection of several commits, `oids` newest first.
fn commits_menu(menu: PopupMenu, focus: FocusHandle, oids: &[SharedString]) -> PopupMenu {
    let count = oids.len();
    let edit = |edit| {
        Box::new(EditCommits {
            oids: oids.to_vec(),
            edit,
        })
    };
    menu.action_context(focus)
        .menu(
            format!("Cherry-pick {count} Commits…"),
            edit(CommitsEdit::CherryPick),
        )
        .menu(
            format!("Squash {count} Commits…"),
            edit(CommitsEdit::Squash),
        )
        .menu(
            format!("Reorder {count} Commits…"),
            edit(CommitsEdit::Reorder),
        )
        .separator()
        .menu(
            "Copy SHAs",
            Box::new(CopyText {
                text: oids.join("\n").into(),
            }),
        )
}

pub const ROW_HEIGHT: Pixels = px(28.);
const REFS_WIDTH: Pixels = px(200.);
const REFS_MIN_WIDTH: Pixels = px(80.);
const AUTHOR_WIDTH: Pixels = px(160.);
const DATE_WIDTH: Pixels = px(130.);
const SHA_WIDTH: Pixels = px(72.);
const PAGE_ROWS: isize = 20;
const SEARCH_LIMIT: usize = 1000;
const SEARCH_DEBOUNCE: Duration = Duration::from_millis(250);

// Graph geometry doesn't follow the theme's text size: lanes are data
// coordinates and must stay aligned across rows.
const LANE_WIDTH: Pixels = px(16.);
const NODE_RADIUS: Pixels = px(5.);
const EDGE_WIDTH: Pixels = px(2.);
const MAX_PAINTED_LANES: u16 = 32;
const GRAPH_MIN_WIDTH: Pixels = px(40.);
const MESSAGE_MIN_WIDTH: Pixels = px(160.);

gpui_kit::actions!(
    ryft,
    [
        SelectPrevious,
        SelectNext,
        SelectFirst,
        SelectLast,
        SelectPageUp,
        SelectPageDown,
        FocusDetails,
        FocusGraph
    ]
);

pub fn init(cx: &mut App) {
    let context = Some("GraphView");
    cx.bind_keys([
        KeyBinding::new("up", SelectPrevious, context),
        KeyBinding::new("k", SelectPrevious, context),
        KeyBinding::new("down", SelectNext, context),
        KeyBinding::new("j", SelectNext, context),
        KeyBinding::new("home", SelectFirst, context),
        KeyBinding::new("end", SelectLast, context),
        KeyBinding::new("pageup", SelectPageUp, context),
        KeyBinding::new("pagedown", SelectPageDown, context),
        KeyBinding::new("enter", FocusDetails, context),
    ]);
}

pub enum GraphViewEvent {
    FocusDetails,
}

#[derive(Default)]
struct SearchState {
    generation: u64,
    cancel: Option<Arc<AtomicBool>>,
    matches: Vec<u32>,
    current: Option<usize>,
    running: bool,
    has_query: bool,
}

pub struct GraphView {
    repository: Entity<Repository>,
    github: Entity<GitHubRepository>,
    focus_handle: FocusHandle,
    scroll_handle: UniformListScrollHandle,
    last_selection: Option<Selection>,
    pending_scroll: Option<Selection>,
    /// The commits a Shift-click selected along with the selected one,
    /// newest first; empty unless there are at least two.
    marked: Vec<ryft_git::Oid>,
    search_input: Entity<InputState>,
    search: SearchState,
    search_task: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<GraphViewEvent> for GraphView {}

impl GraphView {
    pub fn new(
        repository: Entity<Repository>,
        github: Entity<GitHubRepository>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let search_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(if cfg!(target_os = "macos") {
                "Search commits (⌘F)"
            } else {
                "Search commits (Ctrl+F)"
            })
        });
        let subscriptions = vec![
            cx.observe(&github, |_, _, cx| cx.notify()),
            cx.observe(&repository, |this, _, cx| {
                this.follow_selection(cx);
                cx.notify();
            }),
            cx.subscribe(
                &search_input,
                |this, _, event: &InputEvent, cx| match event {
                    InputEvent::Change => this.schedule_search(cx),
                    InputEvent::PressEnter { shift, .. } => {
                        this.step_search(if *shift { -1 } else { 1 }, cx)
                    }
                    _ => {}
                },
            ),
        ];
        Self {
            repository,
            github,
            focus_handle: cx.focus_handle().tab_stop(true),
            scroll_handle: UniformListScrollHandle::new(),
            last_selection: None,
            pending_scroll: None,
            marked: Vec::new(),
            search_input,
            search: SearchState::default(),
            search_task: Task::ready(()),
            _subscriptions: subscriptions,
        }
    }

    pub fn focus_handle(&self) -> &FocusHandle {
        &self.focus_handle
    }

    pub fn search_input(&self) -> &Entity<InputState> {
        &self.search_input
    }

    /// Scrolls to a selection made elsewhere (sidebar, details, search) once
    /// its row has been laid out, loading more batches when needed.
    fn follow_selection(&mut self, cx: &mut Context<Self>) {
        let selection = self.repository.read(cx).selection();
        if selection != self.last_selection {
            self.last_selection = selection;
            self.marked.clear();
            self.pending_scroll =
                selection.filter(|selection| !matches!(selection, Selection::Stash { .. }));
        }
        // A rewrite (reorder, squash, amend) replaces marked commits; acting
        // on the old ones would cherry-pick commits no branch has anymore.
        if let Some(topology) = &self.repository.read(cx).history().topology {
            self.marked
                .retain(|oid| topology.row_by_oid.contains_key(oid));
            if self.marked.len() < 2 {
                self.marked.clear();
            }
        }
        let Some(pending) = self.pending_scroll else {
            return;
        };
        let history = self.repository.read(cx).history();
        match history.display_of_selection(&pending) {
            Some(display) if display < history.display_count() => {
                self.scroll_handle
                    .scroll_to_item(display, ScrollStrategy::Center);
                self.pending_scroll = None;
            }
            Some(display) => {
                let row = display.saturating_sub(usize::from(history.has_wip));
                self.repository
                    .update(cx, |repository, cx| repository.ensure_row_laid_out(row, cx));
            }
            None if history.topology.is_some() && !history.loading => self.pending_scroll = None,
            None => {}
        }
    }

    /// Compares the clicked commit with the selected one, see `compare_selection`.
    fn compare_display(&mut self, display: usize, cx: &mut Context<Self>) {
        let repository = self.repository.read(cx);
        let Some(RowContent::Commit { oid, .. }) = repository.history().row_content(display) else {
            return;
        };
        let selection = compare_selection(repository.selection(), oid);
        self.last_selection = Some(selection);
        self.marked.clear();
        self.pending_scroll = None;
        self.repository
            .update(cx, |repository, cx| repository.select(selection, cx));
    }

    fn select_display(&mut self, display: usize, cx: &mut Context<Self>) {
        let selection = match self.repository.read(cx).history().row_content(display) {
            Some(RowContent::Wip) => Selection::Wip,
            Some(RowContent::Commit { oid, .. }) => Selection::Commit(oid),
            None => return,
        };
        self.last_selection = Some(selection);
        self.pending_scroll = None;
        self.marked.clear();
        self.scroll_handle
            .scroll_to_item(display, ScrollStrategy::Nearest);
        self.repository
            .update(cx, |repository, cx| repository.select(selection, cx));
    }

    /// Marks the commits from the selected one to the Shift-clicked row at
    /// `display`; the selected commit stays the one the details show. The
    /// graph interleaves branches, so only the line of history between the
    /// two is marked, and a click on another line selects that commit instead.
    fn extend_selection(&mut self, display: usize, cx: &mut Context<Self>) {
        let repository = self.repository.read(cx);
        let history = repository.history();
        let anchor = match repository.selection() {
            Some(Selection::Commit(oid)) => Some(oid),
            _ => None,
        };
        let clicked = match history.row_content(display) {
            Some(RowContent::Commit { oid, .. }) => Some(oid),
            _ => None,
        };
        let line = match (anchor, clicked, history.topology.as_deref()) {
            (Some(anchor), Some(clicked), Some(topology)) => {
                first_parent_line(topology, anchor, clicked)
            }
            _ => None,
        };
        match line {
            Some(line) => {
                self.marked = if line.len() < 2 { Vec::new() } else { line };
                cx.notify();
            }
            None => self.select_display(display, cx),
        }
    }

    /// Selects a topology row that may not be laid out yet.
    fn select_row(&mut self, row: u32, cx: &mut Context<Self>) {
        let Some(oid) = self
            .repository
            .read(cx)
            .history()
            .topology
            .as_ref()
            .and_then(|topology| topology.oids.get(row as usize).copied())
        else {
            return;
        };
        self.repository.update(cx, |repository, cx| {
            repository.select(Selection::Commit(oid), cx)
        });
        self.follow_selection(cx);
    }

    fn move_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let repository = self.repository.read(cx);
        let history = repository.history();
        let count = history.display_count();
        if count == 0 {
            return;
        }
        let current = repository
            .selection()
            .and_then(|selection| history.display_of_selection(&selection));
        let target = match current {
            Some(current) => current.saturating_add_signed(delta).min(count - 1),
            None => 0,
        };
        self.select_display(target, cx);
    }

    fn select_last(&mut self, cx: &mut Context<Self>) {
        let total = self.repository.read(cx).history().total_rows();
        if total > 0 {
            self.select_row(total as u32 - 1, cx);
        }
    }

    fn schedule_search(&mut self, cx: &mut Context<Self>) {
        let query = self.search_input.read(cx).value().trim().to_string();
        self.search.generation += 1;
        if let Some(cancel) = self.search.cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        self.search.matches.clear();
        self.search.current = None;
        self.search.has_query = !query.is_empty();
        self.search.running = self.search.has_query;
        if query.is_empty() {
            self.search_task = Task::ready(());
            cx.notify();
            return;
        }
        let generation = self.search.generation;
        let cancel = Arc::new(AtomicBool::new(false));
        self.search.cancel = Some(cancel.clone());
        let repository = self.repository.read(cx);
        let workdir = repository.workdir().to_path_buf();
        let topology = repository.history().topology.clone();
        let timer = cx.background_executor().timer(SEARCH_DEBOUNCE);
        self.search_task = cx.spawn(async move |this, cx| {
            timer.await;
            let Some(topology) = topology else {
                return;
            };
            let search_cancel = cancel.clone();
            let result = cx
                .background_spawn(async move {
                    search_commits(&workdir, &topology, &query, &search_cancel, SEARCH_LIMIT)
                })
                .await;
            this.update(cx, |this, cx| {
                if this.search.generation != generation || cancel.load(Ordering::Relaxed) {
                    return;
                }
                this.search.running = false;
                match result {
                    Ok(matches) => {
                        this.search.matches = matches;
                        if !this.search.matches.is_empty() {
                            this.search.current = Some(0);
                            let row = this.search.matches[0];
                            this.select_row(row, cx);
                        }
                    }
                    Err(error) => tracing::warn!("search failed: {error}"),
                }
                cx.notify();
            })
            .log_err();
        });
        cx.notify();
    }

    fn step_search(&mut self, delta: isize, cx: &mut Context<Self>) {
        let count = self.search.matches.len();
        if count == 0 {
            return;
        }
        let next = match self.search.current {
            Some(current) => (current as isize + delta).rem_euclid(count as isize) as usize,
            None => 0,
        };
        self.search.current = Some(next);
        let row = self.search.matches[next];
        self.select_row(row, cx);
        cx.notify();
    }

    pub fn render_search(&self, cx: &App) -> impl IntoElement {
        let suffix: Option<SharedString> = if !self.search.has_query {
            None
        } else if self.search.running {
            Some("…".into())
        } else if self.search.matches.is_empty() {
            Some("No results".into())
        } else {
            let current = self.search.current.map_or(0, |current| current + 1);
            let total = self.search.matches.len();
            let more = if total >= SEARCH_LIMIT { "+" } else { "" };
            Some(format!("{current} / {total}{more}").into())
        };
        Input::new(&self.search_input)
            .id("commit-search")
            .small()
            .w(px(360.))
            .prefix(Icon::new(IconName::Search).small())
            .when_some(suffix, |input, suffix| {
                input.suffix(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(suffix),
                )
            })
    }

    fn render_header(&self, graph_width: Pixels, cx: &App) -> impl IntoElement {
        let label = |text: &'static str| {
            div()
                .truncate()
                .text_xs()
                .font_semibold()
                .text_color(cx.theme().muted_foreground)
                .child(text)
        };
        h_flex()
            .h(ROW_HEIGHT)
            .flex_none()
            .px_2()
            .gap_2()
            .bg(cx.theme().list_head)
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                div()
                    .w(REFS_WIDTH)
                    .min_w(REFS_MIN_WIDTH)
                    .child(label("BRANCH / TAG")),
            )
            .child(
                div()
                    .w(graph_width)
                    .min_w(GRAPH_MIN_WIDTH)
                    .child(label("GRAPH")),
            )
            .child(
                div()
                    .flex_1()
                    .min_w(MESSAGE_MIN_WIDTH)
                    .child(label("COMMIT MESSAGE")),
            )
            .child(div().w(AUTHOR_WIDTH).flex_none().child(label("AUTHOR")))
            .child(div().w(DATE_WIDTH).flex_none().child(label("DATE")))
            .child(div().w(SHA_WIDTH).flex_none().child(label("SHA")))
    }

    fn render_rows(
        &mut self,
        range: Range<usize>,
        graph_width: Pixels,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        self.repository.update(cx, |repository, cx| {
            repository.request_rows(range.clone(), cx)
        });
        let repository = self.repository.read(cx);
        let history = repository.history();
        let selection = repository.selection();
        let snapshot = repository.snapshot().cloned();
        let status = repository.status().clone();
        let github = self.github.read(cx);
        let wip = WipContext {
            has_wip: history.has_wip,
            head_display: history.head_display(),
        };
        let mut rows = Vec::with_capacity(range.len());
        for display in range {
            let Some(content) = history.row_content(display) else {
                continue;
            };
            let Some(graph_row) = history.rows.get(display).cloned() else {
                continue;
            };
            let node = match content {
                RowContent::Wip => NodeKind::Wip,
                _ if wip.head_display == Some(display) => NodeKind::Head,
                _ if graph_row.parent_count > 1 => NodeKind::Merge,
                _ => NodeKind::Commit,
            };
            let node_color = lane_color(graph_row.node_color);
            let parent_count = usize::from(graph_row.parent_count);
            let graph = graph_cell(graph_row, display, node, wip, graph_width);
            let element = match content {
                RowContent::Wip => ListItem::new("wip-row")
                    .selected(selection == Some(Selection::Wip))
                    .w_full()
                    .h(ROW_HEIGHT)
                    .px_2()
                    .child(
                        h_flex()
                            .w_full()
                            .h_full()
                            .gap_2()
                            .child(div().w(REFS_WIDTH).min_w(REFS_MIN_WIDTH))
                            .child(graph)
                            .child(
                                h_flex()
                                    .flex_1()
                                    .min_w(MESSAGE_MIN_WIDTH)
                                    .gap_2()
                                    .text_sm()
                                    .child(div().italic().child("// WIP"))
                                    .child(
                                        div()
                                            .min_w_0()
                                            .truncate()
                                            .text_xs()
                                            .text_color(cx.theme().muted_foreground)
                                            .child(format!(
                                                "{} staged · {} unstaged · {} conflicts",
                                                status.staged.len(),
                                                status.unstaged.len(),
                                                status.conflicted.len()
                                            )),
                                    ),
                            ),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.focus_handle.focus(window, cx);
                        this.select_display(display, cx);
                    }))
                    .into_any_element(),
                // The chunk holding this row is still being read: the lanes,
                // refs and SHA come from the topology, the text follows.
                RowContent::Commit {
                    oid, summary: None, ..
                } => {
                    let labels = snapshot
                        .as_ref()
                        .and_then(|snapshot| snapshot.labels_by_oid.get(&oid))
                        .cloned()
                        .unwrap_or_default();
                    ListItem::new(keyed_id("pending-row", oid.to_string()))
                        .selected(commit_selected(selection, oid) || self.marked.contains(&oid))
                        .w_full()
                        .h(ROW_HEIGHT)
                        .px_2()
                        .child(
                            h_flex()
                                .w_full()
                                .h_full()
                                .gap_2()
                                .text_sm()
                                .child(
                                    h_flex()
                                        .w(REFS_WIDTH)
                                        .min_w(REFS_MIN_WIDTH)
                                        .overflow_hidden()
                                        .child(render_ref_pills(
                                            &labels,
                                            Some(node_color),
                                            snapshot.as_deref(),
                                            cx,
                                        )),
                                )
                                .child(graph)
                                .child(div().flex_1().min_w(MESSAGE_MIN_WIDTH))
                                .child(div().w(AUTHOR_WIDTH).flex_none())
                                .child(div().w(DATE_WIDTH).flex_none())
                                .child(
                                    div()
                                        .w(SHA_WIDTH)
                                        .flex_none()
                                        .font_family(cx.theme().mono_font_family.clone())
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(short_sha(oid)),
                                ),
                        )
                        .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                            this.focus_handle.focus(window, cx);
                            if event.modifiers().secondary(cx) {
                                this.compare_display(display, cx);
                            } else if event.modifiers().shift {
                                this.extend_selection(display, cx);
                            } else {
                                this.select_display(display, cx);
                            }
                        }))
                        .into_any_element()
                }
                RowContent::Commit {
                    summary: Some(summary),
                    ..
                } => {
                    let selected = commit_selected(selection, summary.oid)
                        || self.marked.contains(&summary.oid);
                    // A row of a multiple selection offers what applies to
                    // all of its commits.
                    let marked: Option<Vec<SharedString>> =
                        self.marked.contains(&summary.oid).then(|| {
                            self.marked
                                .iter()
                                .map(|oid| oid.to_string().into())
                                .collect()
                        });
                    let labels = snapshot
                        .as_ref()
                        .and_then(|snapshot| snapshot.labels_by_oid.get(&summary.oid))
                        .cloned()
                        .unwrap_or_default();
                    ListItem::new(keyed_id("commit-row", summary.oid.to_string()))
                        .selected(selected)
                        .w_full()
                        .h(ROW_HEIGHT)
                        .px_2()
                        .child(
                            h_flex()
                                .w_full()
                                .h_full()
                                .gap_2()
                                .text_sm()
                                .child(
                                    h_flex()
                                        .w(REFS_WIDTH)
                                        .min_w(REFS_MIN_WIDTH)
                                        .overflow_hidden()
                                        .child(render_ref_pills(
                                            &labels,
                                            Some(node_color),
                                            snapshot.as_deref(),
                                            cx,
                                        )),
                                )
                                .child(graph)
                                .child(
                                    h_flex()
                                        .flex_1()
                                        .min_w(MESSAGE_MIN_WIDTH)
                                        .gap_1p5()
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .truncate()
                                                .child(summary.summary.clone()),
                                        )
                                        .when_some(github.checks(summary.oid), |this, checks| {
                                            this.child(github_view::render_commit_checks(
                                                summary.oid,
                                                checks,
                                                cx,
                                            ))
                                        })
                                        .when(summary.signed, |this| {
                                            this.child(signing_view::render_signature_icon(
                                                summary.oid,
                                                &signature_badge(
                                                    repository.signature(summary.oid),
                                                    github.verification(summary.oid),
                                                ),
                                                cx,
                                            ))
                                        }),
                                )
                                .child(
                                    h_flex()
                                        .w(AUTHOR_WIDTH)
                                        .flex_none()
                                        .gap_1p5()
                                        .child(avatar(
                                            &summary.author_name,
                                            &summary.author_email,
                                            px(16.),
                                            cx,
                                        ))
                                        .child(
                                            div()
                                                .min_w_0()
                                                .truncate()
                                                .text_color(cx.theme().muted_foreground)
                                                .child(summary.author_name.clone()),
                                        ),
                                )
                                .child(
                                    div()
                                        .w(DATE_WIDTH)
                                        .flex_none()
                                        .truncate()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(relative_date(summary.author_time)),
                                )
                                .child(
                                    div()
                                        .w(SHA_WIDTH)
                                        .flex_none()
                                        .font_family(cx.theme().mono_font_family.clone())
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(short_sha(summary.oid)),
                                ),
                        )
                        .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                            this.focus_handle.focus(window, cx);
                            if event.modifiers().secondary(cx) {
                                this.compare_display(display, cx);
                            } else if event.modifiers().shift {
                                this.extend_selection(display, cx);
                            } else {
                                this.select_display(display, cx);
                            }
                        }))
                        .context_menu({
                            let focus = self.focus_handle.clone();
                            let oid: SharedString = summary.oid.to_string().into();
                            let label: SharedString =
                                format!("{} {}", short_sha(summary.oid), summary.summary).into();
                            let message: SharedString = summary.summary.clone().into();
                            let is_head = node == NodeKind::Head;
                            move |menu, _, _| {
                                if let Some(marked) = &marked {
                                    return commits_menu(menu, focus.clone(), marked);
                                }
                                commit_menu(
                                    menu,
                                    focus.clone(),
                                    &oid,
                                    &label,
                                    &message,
                                    is_head,
                                    parent_count,
                                )
                            }
                        })
                        .into_any_element()
                }
            };
            rows.push(element);
        }
        rows
    }
}

/// The commits from the newer of `a` and `b` down its first parents to the
/// older one, newest first, or `None` when the older one isn't on that line.
fn first_parent_line(
    topology: &ryft_git::Topology,
    a: ryft_git::Oid,
    b: ryft_git::Oid,
) -> Option<Vec<ryft_git::Oid>> {
    let (a, b) = (*topology.row_by_oid.get(&a)?, *topology.row_by_oid.get(&b)?);
    let (mut row, end) = (a.min(b), a.max(b));
    let mut line = vec![*topology.oids.get(row as usize)?];
    // Parents always sit on later rows, so the walk ends.
    while row < end {
        row = *topology.parents.get(row as usize)?.first()?;
        line.push(*topology.oids.get(row as usize)?);
    }
    (row == end).then_some(line)
}

/// Whether the row of `oid` shows as selected: it is the selected commit or
/// one side of the comparison.
fn commit_selected(selection: Option<Selection>, oid: ryft_git::Oid) -> bool {
    match selection {
        Some(Selection::Commit(selected)) => selected == oid,
        Some(Selection::Compare { base, target, .. }) => base == oid || target == oid,
        _ => false,
    }
}

/// The selection after a ⌘-click (Ctrl-click elsewhere) on `clicked`: it is
/// compared directly with the selected commit, or with the base of the
/// current comparison. Clicking the base again ends the comparison.
fn compare_selection(current: Option<Selection>, clicked: ryft_git::Oid) -> Selection {
    match current {
        Some(Selection::Commit(base) | Selection::Compare { base, .. }) if base != clicked => {
            Selection::Compare {
                base,
                target: clicked,
                mode: CompareMode::Direct,
            }
        }
        _ => Selection::Commit(clicked),
    }
}

#[derive(Clone, Copy)]
struct WipContext {
    has_wip: bool,
    head_display: Option<usize>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NodeKind {
    Commit,
    Merge,
    Head,
    Wip,
}

fn graph_cell(
    row: GraphRow,
    display: usize,
    node: NodeKind,
    wip: WipContext,
    width: Pixels,
) -> impl IntoElement {
    canvas(
        |_, _, _| {},
        move |bounds, _, window, cx| {
            window.with_content_mask(Some(ContentMask { bounds }), |window| {
                paint_graph_row(bounds, &row, display, node, wip, window, cx)
            })
        },
    )
    .w(width)
    .min_w(GRAPH_MIN_WIDTH)
    .h(ROW_HEIGHT)
}

fn lane_x(bounds: &Bounds<Pixels>, lane: u16) -> Pixels {
    bounds.left() + LANE_WIDTH * (f32::from(lane) + 0.5)
}

fn paint_graph_row(
    bounds: Bounds<Pixels>,
    row: &GraphRow,
    display: usize,
    node: NodeKind,
    wip: WipContext,
    window: &mut Window,
    cx: &mut App,
) {
    let theme = cx.theme();
    let background = theme.background;
    let muted = theme.muted_foreground;
    let top = bounds.top();
    let bottom = bounds.bottom();
    let middle = top + bounds.size.height / 2.;
    for segment in &row.segments {
        if segment.from_lane >= MAX_PAINTED_LANES && segment.to_lane >= MAX_PAINTED_LANES {
            continue;
        }
        let (start_y, end_y) = match segment.half {
            Half::Top => (top, middle),
            Half::Bottom => (middle, bottom),
        };
        let start = point(lane_x(&bounds, segment.from_lane), start_y);
        let end = point(lane_x(&bounds, segment.to_lane), end_y);
        let dashed = wip.has_wip
            && segment.from_lane == 0
            && segment.to_lane == 0
            && wip.head_display.is_some_and(|head| {
                display < head || (display == head && segment.half == Half::Top)
            });
        let mut builder = PathBuilder::stroke(EDGE_WIDTH);
        if dashed {
            builder = builder.dash_array(&[px(3.), px(3.)]);
        }
        builder.move_to(start);
        if segment.from_lane == segment.to_lane {
            builder.line_to(end);
        } else {
            let control_y = (start.y + end.y) / 2.;
            builder.cubic_bezier_to(end, point(start.x, control_y), point(end.x, control_y));
        }
        let color = if dashed {
            muted
        } else {
            lane_color(segment.color)
        };
        match builder.build() {
            Ok(path) => window.paint_path(path, color),
            Err(error) => tracing::debug!("couldn't build graph path: {error}"),
        }
    }

    if row.node_lane >= MAX_PAINTED_LANES {
        return;
    }
    let center = point(lane_x(&bounds, row.node_lane), middle);
    let color = lane_color(row.node_color);
    let circle = |radius: Pixels| Bounds::centered_at(center, size(radius * 2., radius * 2.));
    match node {
        NodeKind::Commit => window.paint_quad(
            fill(circle(NODE_RADIUS), color)
                .corner_radii(NODE_RADIUS)
                .border_widths(px(2.))
                .border_color(background),
        ),
        NodeKind::Merge => {
            let radius = px(4.);
            window.paint_quad(fill(circle(radius), color).corner_radii(radius))
        }
        NodeKind::Head => {
            let radius = px(6.);
            window.paint_quad(
                fill(circle(radius), background)
                    .corner_radii(radius)
                    .border_widths(px(2.))
                    .border_color(color),
            )
        }
        NodeKind::Wip => window.paint_quad(
            fill(circle(NODE_RADIUS), background)
                .corner_radii(NODE_RADIUS)
                .border_widths(px(1.5))
                .border_color(muted),
        ),
    }
}

pub fn graph_column_width(max_lane_count: u16) -> Pixels {
    LANE_WIDTH * f32::from(max_lane_count.clamp(1, MAX_PAINTED_LANES)) + px(8.)
}

/// A branch being dragged onto another branch, to merge or rebase it.
#[derive(Clone)]
pub struct DraggedBranch {
    pub name: SharedString,
    pub remote: bool,
}

impl Render for DraggedBranch {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        h_flex()
            .h(px(18.))
            .px_1p5()
            .rounded(theme.radius)
            .border_1()
            .border_color(theme.drag_border)
            .bg(theme.background)
            .text_xs()
            .child(self.name.clone())
    }
}

pub fn drag_preview(
    dragged: &DraggedBranch,
    _: gpui_kit::Point<Pixels>,
    _: &mut Window,
    cx: &mut App,
) -> Entity<DraggedBranch> {
    cx.new(|_| dragged.clone())
}

pub fn drop_target_style(
    style: gpui_kit::StyleRefinement,
    _: &DraggedBranch,
    _: &mut Window,
    cx: &mut App,
) -> gpui_kit::StyleRefinement {
    style.bg(cx.theme().drop_target)
}

/// Asks what to do with a branch dropped on the local branch `target`.
pub fn drop_on_branch(target: SharedString) -> impl Fn(&DraggedBranch, &mut Window, &mut App) {
    move |dragged, window, cx| {
        window.dispatch_action(
            Box::new(DropBranch {
                source: dragged.name.clone(),
                source_remote: dragged.remote,
                target: target.clone(),
            }),
            cx,
        )
    }
}

/// What a double click on a branch pill does: switch to the branch, or to a
/// local branch tracking a remote one.
fn branch_checkout(label: &RefLabel, snapshot: &RepoSnapshot) -> Option<Box<dyn Action>> {
    match label.kind {
        RefKind::LocalBranch if !label.is_head => Some(Box::new(CheckoutBranch {
            name: label.name.clone().into(),
        })),
        RefKind::RemoteBranch => snapshot
            .remote_branches
            .iter()
            .find(|branch| branch.full_name == label.full_name)
            .map(|branch| {
                Box::new(CheckoutRemoteBranch {
                    remote: branch.remote.clone().into(),
                    branch: branch.name.clone().into(),
                }) as Box<dyn Action>
            }),
        _ => None,
    }
}

/// Given the repository's snapshot, branch pills are interactive: a double
/// click switches to the branch, local branch pills can be dragged and dropped
/// on each other, and remote branch pills can be dragged.
pub fn render_ref_pills(
    labels: &[RefLabel],
    tint: Option<Hsla>,
    snapshot: Option<&RepoSnapshot>,
    cx: &App,
) -> impl IntoElement + use<> {
    let shown: Vec<RefLabel> = labels.iter().take(2).cloned().collect();
    let hidden = labels.len().saturating_sub(2);
    let all: SharedString = labels
        .iter()
        .map(|label| label.name.as_str())
        .collect::<Vec<_>>()
        .join(", ")
        .into();
    h_flex()
        .gap_1()
        .min_w_0()
        .children(shown.into_iter().map(|label| {
            let pill = ref_pill(&label, tint, cx);
            let Some(snapshot) = snapshot
                .filter(|_| matches!(label.kind, RefKind::LocalBranch | RefKind::RemoteBranch))
            else {
                return pill.into_any_element();
            };
            let checkout = branch_checkout(&label, snapshot);
            let name: SharedString = label.name.clone().into();
            let remote = label.kind == RefKind::RemoteBranch;
            div()
                .id(keyed_id("ref-pill", label.full_name.clone()))
                .flex_shrink_0()
                .rounded(cx.theme().radius)
                .child(pill)
                .on_drag(
                    DraggedBranch {
                        name: name.clone(),
                        remote,
                    },
                    drag_preview,
                )
                .when(!remote, |this| {
                    this.drag_over::<DraggedBranch>(drop_target_style)
                        .on_drop(drop_on_branch(name))
                })
                // A single click still reaches the row and selects the commit.
                .when_some(checkout, |this, checkout| {
                    this.on_click(move |event: &ClickEvent, window, cx| {
                        if event.click_count() >= 2 {
                            window.dispatch_action(checkout.boxed_clone(), cx);
                        }
                    })
                })
                .test_support()
                .into_any_element()
        }))
        .when(hidden > 0, |this| {
            this.child(
                div()
                    .id(keyed_id("ref-overflow", all.clone()))
                    .flex_none()
                    .px_1()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .tooltip(move |window, cx| {
                        gpui_kit::component::tooltip::Tooltip::new(all.clone()).build(window, cx)
                    })
                    .child(format!("+{hidden}")),
            )
        })
}

/// Local branch pills are tinted with their lane color, so a branch matches its
/// line in the graph.
pub fn ref_pill(label: &RefLabel, tint: Option<Hsla>, cx: &App) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let (icon, background, border, foreground): (
        Option<gpui_kit::assets::IconName>,
        Hsla,
        Hsla,
        Hsla,
    ) = match label.kind {
        RefKind::LocalBranch => {
            let color = tint.unwrap_or(theme.primary);
            (
                label.is_head.then_some(gpui_kit::assets::IconName::Check),
                color.alpha(0.18),
                color.alpha(0.45),
                theme.foreground,
            )
        }
        RefKind::RemoteBranch => (
            Some(gpui_kit::assets::IconName::Cloud),
            theme.muted,
            theme.border,
            theme.muted_foreground,
        ),
        RefKind::Tag => (
            Some(gpui_kit::assets::IconName::Tag),
            theme.transparent,
            theme.border,
            theme.foreground,
        ),
        RefKind::DetachedHead => (
            None,
            theme.warning.alpha(0.18),
            theme.warning.alpha(0.5),
            theme.warning,
        ),
    };
    h_flex()
        .flex_shrink_0()
        .max_w(px(160.))
        .gap_1()
        .px_1p5()
        .h(px(18.))
        .rounded(theme.radius)
        .border_1()
        .border_color(border)
        .bg(background)
        .text_xs()
        .text_color(foreground)
        .when(label.is_head, |this| this.font_semibold())
        .when_some(icon, |this, icon| this.child(Icon::new(icon).xsmall()))
        .child(div().min_w_0().truncate().child(label.name.clone()))
}

/// The avatar color comes from the lane palette, picked by a hash of the email
/// so each author keeps one color.
pub fn avatar(name: &str, email: &str, size: Pixels, cx: &App) -> impl IntoElement + use<> {
    let hash = email.bytes().fold(0u32, |hash, byte| {
        hash.wrapping_mul(31).wrapping_add(u32::from(byte))
    });
    initials_avatar(
        name,
        lane_color((hash % LANE_COLORS.len() as u32) as u8),
        size,
        cx,
    )
}

/// A circle in `color` with up to two initials of `name`.
pub fn initials_avatar(
    name: &str,
    color: Hsla,
    size: Pixels,
    cx: &App,
) -> impl IntoElement + use<> {
    let initials: String = name
        .split_whitespace()
        .filter_map(|part| part.chars().next())
        .take(2)
        .collect::<String>()
        .to_uppercase();
    div()
        .flex_none()
        .size(size)
        .rounded_full()
        .bg(color)
        .flex()
        .items_center()
        .justify_center()
        .text_size(size * 0.5)
        .font_semibold()
        .text_color(cx.theme().primary_foreground)
        .child(if initials.is_empty() {
            "?".to_string()
        } else {
            initials
        })
}

pub fn relative_date(seconds: i64) -> String {
    let Some(then) = Local.timestamp_opt(seconds, 0).single() else {
        return String::new();
    };
    relative_date_from(then, Local::now())
}

fn relative_date_from(then: DateTime<Local>, now: DateTime<Local>) -> String {
    let elapsed = now.signed_duration_since(then);
    let minutes = elapsed.num_minutes();
    let days = now
        .date_naive()
        .signed_duration_since(then.date_naive())
        .num_days();
    if elapsed.num_seconds() < 60 {
        "now".to_string()
    } else if minutes < 60 {
        format!("{minutes} min ago")
    } else if elapsed.num_hours() < 24 && days == 0 {
        let hours = elapsed.num_hours();
        if hours == 1 {
            "1 hour ago".to_string()
        } else {
            format!("{hours} hours ago")
        }
    } else if days == 1 {
        "yesterday".to_string()
    } else if days < 7 {
        format!("{days} days ago")
    } else if then.year() == now.year() {
        then.format("%-d %b").to_string()
    } else {
        then.format("%-d %b %Y").to_string()
    }
}

impl Render for GraphView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let repository = self.repository.read(cx);
        let history = repository.history();
        let count = history.display_count();
        let graph_width = graph_column_width(history.max_lane_count);
        let error = history
            .error
            .clone()
            .or_else(|| repository.load_error().cloned());
        let loading = history.loading && count == 0;
        let empty = !history.loading && count == 0 && error.is_none();

        let body = if let Some(error) = error.filter(|_| count == 0) {
            v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .gap_3()
                .child(div().font_semibold().child("Couldn't read the history"))
                .child(
                    div()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child(error),
                )
                .child(
                    Button::new("history-retry")
                        .outline()
                        .label("Retry")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.repository
                                .update(cx, |repository, cx| repository.reload_history(cx));
                        })),
                )
                .into_any_element()
        } else if loading {
            v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .gap_3()
                .child(crate::brand::loading_mark("history-loading", px(56.)))
                .child(
                    div()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child("Reading history…"),
                )
                .into_any_element()
        } else if empty {
            crate::ui::empty_state(
                gpui_kit::assets::IconName::GitCommitHorizontal,
                "No commits yet",
                "Stage some files and create the first commit.",
            )
            .into_any_element()
        } else {
            div()
                .relative()
                .size_full()
                .child(
                    uniform_list(
                        "history-rows",
                        count,
                        cx.processor(move |this, range: Range<usize>, _window, cx| {
                            this.render_rows(range, graph_width, cx)
                        }),
                    )
                    .track_scroll(&self.scroll_handle)
                    .size_full(),
                )
                .child(Scrollbar::vertical(&self.scroll_handle))
                .into_any_element()
        };

        v_flex()
            .id("graph-view")
            .key_context("GraphView")
            .track_focus(&self.focus_handle)
            .size_full()
            .min_w_0()
            .bg(cx.theme().background)
            .on_action(cx.listener(|this, _: &SelectPrevious, _, cx| this.move_selection(-1, cx)))
            .on_action(cx.listener(|this, _: &SelectNext, _, cx| this.move_selection(1, cx)))
            .on_action(cx.listener(|this, _: &SelectFirst, _, cx| this.select_display(0, cx)))
            .on_action(cx.listener(|this, _: &SelectLast, _, cx| this.select_last(cx)))
            .on_action(
                cx.listener(|this, _: &SelectPageUp, _, cx| this.move_selection(-PAGE_ROWS, cx)),
            )
            .on_action(
                cx.listener(|this, _: &SelectPageDown, _, cx| this.move_selection(PAGE_ROWS, cx)),
            )
            .on_action(
                cx.listener(|_, _: &FocusDetails, _, cx| cx.emit(GraphViewEvent::FocusDetails)),
            )
            .child(self.render_header(graph_width, cx))
            .child(div().flex_1().min_h_0().child(body))
    }
}

#[cfg(test)]
mod tests {
    use chrono::{Duration, Local, TimeZone as _};
    use ryft_git::{CompareMode, Oid};

    use super::{compare_selection, first_parent_line, relative_date_from};
    use crate::repository::Selection;

    #[test]
    fn shift_click_ranges_follow_one_line_of_history() {
        use std::collections::HashMap;

        use smallvec::smallvec;

        let oid = |byte: u8| Oid::from_bytes(&[byte; 20]).unwrap();
        let (feature2, main1, feature1, base) = (oid(1), oid(2), oid(3), oid(4));
        // A feature branch and main both grow from `base`; the graph shows
        // main's commit between the two feature commits.
        let topology = ryft_git::Topology {
            oids: vec![feature2, main1, feature1, base],
            parents: vec![smallvec![2], smallvec![3], smallvec![3], smallvec![]],
            row_by_oid: HashMap::from([(feature2, 0), (main1, 1), (feature1, 2), (base, 3)]),
        };
        assert_eq!(
            first_parent_line(&topology, base, feature2),
            Some(vec![feature2, feature1, base])
        );
        assert_eq!(
            first_parent_line(&topology, main1, base),
            Some(vec![main1, base])
        );
        assert_eq!(first_parent_line(&topology, feature2, main1), None);
        assert_eq!(
            first_parent_line(&topology, feature1, feature1),
            Some(vec![feature1])
        );
    }

    #[test]
    fn secondary_click_compares_with_the_selection() {
        let a = Oid::from_str("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa").unwrap();
        let b = Oid::from_str("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb").unwrap();
        let c = Oid::from_str("cccccccccccccccccccccccccccccccccccccccc").unwrap();
        let compare = |base, target| Selection::Compare {
            base,
            target,
            mode: CompareMode::Direct,
        };
        let from_merge_base = Selection::Compare {
            base: a,
            target: b,
            mode: CompareMode::MergeBase,
        };
        // A fresh ⌘-click compares directly, whatever the shown comparison.
        assert_eq!(compare_selection(Some(from_merge_base), c), compare(a, c));
        assert_eq!(
            compare_selection(Some(Selection::Commit(a)), b),
            compare(a, b)
        );
        assert_eq!(compare_selection(Some(compare(a, b)), c), compare(a, c));
        assert_eq!(
            compare_selection(Some(compare(a, b)), a),
            Selection::Commit(a)
        );
        assert_eq!(
            compare_selection(Some(Selection::Commit(a)), a),
            Selection::Commit(a)
        );
        assert_eq!(
            compare_selection(Some(Selection::Wip), b),
            Selection::Commit(b)
        );
        assert_eq!(compare_selection(None, b), Selection::Commit(b));
    }

    #[gpui_kit::test]
    async fn shift_click_selects_a_range_of_commits(cx: &mut gpui_kit::TestAppContext) {
        use std::time::Duration;

        use gpui_kit::{
            AppContext as _, Modifiers,
            test::{TestAppContextExt as _, TestWindowExt as _},
        };
        use ryft_git::test_support::TestRepo;

        use crate::{
            keyed_id,
            workspace::tests::{init_test_app, open_workspace},
        };

        cx.executor().allow_parking();
        let config_dir = tempfile::tempdir().unwrap();
        cx.update(|cx| init_test_app(config_dir.path(), cx));
        let repo = TestRepo::new().unwrap();
        let mut commits = Vec::new();
        for summary in ["One", "Two", "Three", "Four"] {
            repo.write("f.txt", summary).unwrap();
            commits.push(repo.commit_all(summary).unwrap());
        }
        let row = |oid: Oid| keyed_id("commit-row", oid.to_string());
        let (handle, workspace) = open_workspace(&repo, cx);
        let timeout = Duration::from_secs(30);
        cx.wait_for(handle, timeout, |window, _| {
            window.try_find(row(commits[0])).is_some()
        })
        .await;
        let graph = cx.update(|cx| workspace.read(cx).graph_view().cloned().unwrap());
        let repository = cx.update(|cx| workspace.read(cx).repository().cloned().unwrap());
        let shift = Modifiers {
            shift: true,
            ..Modifiers::default()
        };

        cx.update_window(handle, |_, window, cx| {
            window.click(row(commits[1]), cx);
            window.click_with_modifiers(row(commits[3]), shift, cx);
        })
        .unwrap();
        cx.update(|cx| {
            assert_eq!(
                graph.read(cx).marked,
                vec![commits[3], commits[2], commits[1]]
            );
            // The details keep showing the commit clicked first.
            assert_eq!(
                repository.read(cx).selection(),
                Some(Selection::Commit(commits[1]))
            );
        });

        // A Shift-click further down shrinks the range from the same commit.
        cx.update_window(handle, |_, window, cx| {
            window.click_with_modifiers(row(commits[0]), shift, cx)
        })
        .unwrap();
        cx.update(|cx| assert_eq!(graph.read(cx).marked, vec![commits[1], commits[0]]));

        cx.update_window(handle, |_, window, cx| window.click(row(commits[2]), cx))
            .unwrap();
        cx.update(|cx| {
            assert!(graph.read(cx).marked.is_empty());
            assert_eq!(
                repository.read(cx).selection(),
                Some(Selection::Commit(commits[2]))
            );
        });

        // Rewriting a marked commit drops it, which leaves too few to act on,
        // although the selected commit still exists.
        cx.update_window(handle, |_, window, cx| {
            window.click_with_modifiers(row(commits[3]), shift, cx)
        })
        .unwrap();
        cx.update(|cx| assert_eq!(graph.read(cx).marked, vec![commits[3], commits[2]]));
        repo.git(&["commit", "-q", "--amend", "-m", "Four amended"])
            .unwrap();
        cx.update(|cx| {
            repository.update(cx, |repository, cx| {
                repository.refresh(crate::repository::RefreshScope::ALL, cx)
            })
        });
        cx.wait_for(handle, timeout, |_, cx| {
            repository
                .read(cx)
                .history()
                .topology
                .as_ref()
                .is_some_and(|topology| !topology.row_by_oid.contains_key(&commits[3]))
        })
        .await;
        cx.update(|cx| {
            assert!(graph.read(cx).marked.is_empty());
            assert_eq!(
                repository.read(cx).selection(),
                Some(Selection::Commit(commits[2]))
            )
        });
    }

    #[gpui_kit::test]
    async fn compare_view_swaps_and_opens_file_diffs(cx: &mut gpui_kit::TestAppContext) {
        use std::time::Duration;

        use gpui_kit::{
            AppContext as _,
            test::{TestAppContextExt as _, TestWindowExt as _},
        };
        use ryft_git::test_support::TestRepo;

        use crate::{
            keyed_id,
            repository::{FileSource, OpenFile},
            workspace::tests::{init_test_app, open_workspace},
        };

        cx.executor().allow_parking();
        let config_dir = tempfile::tempdir().unwrap();
        cx.update(|cx| init_test_app(config_dir.path(), cx));
        let repo = TestRepo::new().unwrap();
        repo.write("x.txt", "one\n").unwrap();
        let base = repo.commit_all("Add x").unwrap();
        repo.write("y.txt", "why\n").unwrap();
        repo.write("x.txt", "one\ntwo\n").unwrap();
        let target = repo.commit_all("Add y, change x").unwrap();

        let (handle, workspace) = open_workspace(&repo, cx);
        let timeout = Duration::from_secs(30);
        cx.wait_for(handle, timeout, |window, _| {
            window
                .try_find(keyed_id("commit-row", target.to_string()))
                .is_some()
        })
        .await;
        let repository = cx.update(|cx| workspace.read(cx).repository().cloned().unwrap());
        cx.update(|cx| {
            repository.update(cx, |repository, cx| {
                repository.select(
                    Selection::Compare {
                        base,
                        target,
                        mode: CompareMode::Direct,
                    },
                    cx,
                )
            })
        });
        cx.wait_for(handle, timeout, |window, _| {
            window.try_find(keyed_id("commit-file", "y.txt")).is_some()
        })
        .await;
        cx.update_window(handle, |_, window, cx| window.click("compare-swap", cx))
            .unwrap();
        cx.wait_for(handle, timeout, |_, cx| {
            repository.read(cx).selection()
                == Some(Selection::Compare {
                    base: target,
                    target: base,
                    mode: CompareMode::Direct,
                })
        })
        .await;
        cx.wait_for(handle, timeout, |window, _| {
            window.try_find(keyed_id("commit-file", "y.txt")).is_some()
        })
        .await;
        cx.update_window(handle, |_, window, cx| {
            window.click(keyed_id("commit-file", "y.txt"), cx)
        })
        .unwrap();
        cx.wait_for(handle, timeout, |window, cx| {
            repository.read(cx).open_file()
                == Some(&OpenFile {
                    source: FileSource::Compare {
                        base: target,
                        target: base,
                    },
                    path: "y.txt".into(),
                    force: false,
                })
                && !window.find_all(("line", 0usize)).is_empty()
        })
        .await;
    }

    #[gpui_kit::test]
    async fn git_workflow_branch_changes_compare_from_the_merge_base(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::time::Duration;

        use gpui_kit::{
            AppContext as _,
            test::{TestAppContextExt as _, TestWindowExt as _},
        };
        use ryft_git::test_support::TestRepo;

        use crate::{
            keyed_id,
            repository::{FileSource, OpenFile},
            workspace::tests::{init_test_app, open_workspace},
        };

        cx.executor().allow_parking();
        let config_dir = tempfile::tempdir().unwrap();
        cx.update(|cx| init_test_app(config_dir.path(), cx));
        let repo = TestRepo::new().unwrap();
        repo.write("shared.txt", "shared\n").unwrap();
        let fork = repo.commit_all("Shared").unwrap();
        repo.git(&["branch", "topic"]).unwrap();
        repo.write("base-only.txt", "base line\n").unwrap();
        let main = repo.commit_all("Main work").unwrap();
        repo.git(&["switch", "-q", "topic"]).unwrap();
        repo.write("topic-only.txt", "topic line\n").unwrap();
        let topic = repo.commit_all("Topic work").unwrap();

        let (handle, workspace) = open_workspace(&repo, cx);
        let timeout = Duration::from_secs(30);
        cx.wait_for(handle, timeout, |window, _| {
            window
                .try_find(keyed_id("commit-row", topic.to_string()))
                .is_some()
        })
        .await;
        let repository = cx.update(|cx| workspace.read(cx).repository().cloned().unwrap());
        let lists = |window: &mut gpui_kit::Window, path: &str| {
            window.try_find(keyed_id("commit-file", path)).is_some()
        };
        cx.update_window(handle, |_, window, cx| {
            window.dispatch_action(
                Box::new(crate::CompareBranchChanges {
                    base: main.to_string().into(),
                }),
                cx,
            )
        })
        .unwrap();
        cx.wait_for(handle, timeout, |window, _| {
            lists(window, "topic-only.txt") && !lists(window, "base-only.txt")
        })
        .await;
        cx.update(|cx| {
            assert_eq!(
                repository.read(cx).selection(),
                Some(Selection::Compare {
                    base: main,
                    target: topic,
                    mode: CompareMode::MergeBase,
                })
            )
        });
        cx.update_window(handle, |_, window, cx| {
            window.click(keyed_id("commit-file", "topic-only.txt"), cx)
        })
        .unwrap();
        cx.wait_for(handle, timeout, |window, cx| {
            repository.read(cx).open_file()
                == Some(&OpenFile {
                    source: FileSource::Compare {
                        base: fork,
                        target: topic,
                    },
                    path: "topic-only.txt".into(),
                    force: false,
                })
                && !window.find_all(("line", 0usize)).is_empty()
        })
        .await;

        cx.update_window(handle, |_, window, cx| {
            window.click("compare-mode-direct", cx)
        })
        .unwrap();
        cx.wait_for(handle, timeout, |window, cx| {
            lists(window, "base-only.txt") && repository.read(cx).open_file().is_none()
        })
        .await;
        cx.update_window(handle, |_, window, cx| {
            window.click("compare-mode-merge-base", cx)
        })
        .unwrap();
        cx.wait_for(handle, timeout, |window, _| {
            lists(window, "topic-only.txt") && !lists(window, "base-only.txt")
        })
        .await;
        cx.update_window(handle, |_, window, cx| window.click("compare-swap", cx))
            .unwrap();
        cx.wait_for(handle, timeout, |window, cx| {
            repository.read(cx).selection()
                == Some(Selection::Compare {
                    base: topic,
                    target: main,
                    mode: CompareMode::MergeBase,
                })
                && lists(window, "base-only.txt")
                && !lists(window, "topic-only.txt")
        })
        .await;
        cx.update_window(handle, |_, window, cx| window.click("compare-close", cx))
            .unwrap();
        cx.wait_for(handle, timeout, |_, cx| {
            repository.read(cx).selection() == Some(Selection::Commit(main))
        })
        .await;
        assert_eq!(repo.head().unwrap(), topic);
        assert_eq!(
            repo.git(&["branch", "--show-current"]).unwrap().trim(),
            "topic"
        );
    }

    #[gpui_kit::test]
    async fn dropping_a_branch_on_the_current_branch_merges_it(cx: &mut gpui_kit::TestAppContext) {
        use std::time::Duration;

        use gpui_kit::{
            AppContext as _,
            test::{TestAppContextExt as _, TestWindowExt as _},
        };
        use ryft_git::test_support::TestRepo;

        use crate::{
            keyed_id,
            workspace::tests::{init_test_app, open_workspace},
        };

        cx.executor().allow_parking();
        let config_dir = tempfile::tempdir().unwrap();
        cx.update(|cx| init_test_app(config_dir.path(), cx));
        let repo = TestRepo::new().unwrap();
        repo.write("a.txt", "one\n").unwrap();
        repo.commit_all("Base").unwrap();
        repo.git(&["checkout", "-q", "-b", "feature"]).unwrap();
        repo.write("b.txt", "feature\n").unwrap();
        let feature = repo.commit_all("Feature").unwrap();
        repo.git(&["checkout", "-q", "main"]).unwrap();

        let (handle, _workspace) = open_workspace(&repo, cx);
        let timeout = Duration::from_secs(30);
        cx.wait_for(handle, timeout, |window, _| {
            window
                .try_find(keyed_id("ref-pill", "refs/heads/feature"))
                .is_some()
                && window
                    .try_find(keyed_id("ref-pill", "refs/heads/main"))
                    .is_some()
        })
        .await;
        cx.update_window(handle, |_, window, cx| {
            window.drag_to(
                keyed_id("ref-pill", "refs/heads/feature"),
                keyed_id("ref-pill", "refs/heads/main"),
                cx,
            )
        })
        .unwrap();
        cx.wait_for(handle, timeout, |window, _| {
            window.try_find("dialog-ok").is_some()
        })
        .await;
        cx.update_window(handle, |_, window, cx| window.click("dialog-ok", cx))
            .unwrap();
        let feature = feature.to_string();
        cx.wait_for(handle, timeout, |_, _| {
            repo.git(&["branch", "--contains", &feature])
                .unwrap()
                .lines()
                .any(|line| line.trim_start_matches(['*', ' ']) == "main")
        })
        .await;
    }

    #[gpui_kit::test]
    async fn git_workflow_dropping_a_branch_merges_with_the_chosen_mode(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::time::Duration;

        use gpui_kit::{
            AppContext as _,
            test::{TestAppContextExt as _, TestWindowExt as _},
        };
        use ryft_git::test_support::TestRepo;

        use crate::{
            keyed_id,
            workspace::tests::{init_test_app, open_workspace},
        };

        cx.executor().allow_parking();
        let config_dir = tempfile::tempdir().unwrap();
        cx.update(|cx| {
            cx.set_reduce_motion(true);
            init_test_app(config_dir.path(), cx);
        });
        let repo = TestRepo::new().unwrap();
        repo.write("a.txt", "one\n").unwrap();
        let base = repo.commit_all("Base").unwrap();
        repo.git(&["branch", "release"]).unwrap();
        repo.git(&["switch", "-q", "-c", "other"]).unwrap();
        repo.write("c.txt", "other\n").unwrap();
        let other = repo.commit_all("Other").unwrap();
        repo.git(&["switch", "-q", "-c", "feature", &base.to_string()])
            .unwrap();
        repo.write("b.txt", "feature\n").unwrap();
        let feature = repo.commit_all("Feature").unwrap();
        repo.git(&["switch", "-q", "main"]).unwrap();
        let rev = |revision: &str| {
            repo.git(&["rev-parse", revision])
                .unwrap()
                .trim()
                .to_string()
        };

        let (handle, workspace) = open_workspace(&repo, cx);
        let timeout = Duration::from_secs(30);
        cx.wait_for(handle, timeout, |window, _| {
            window
                .try_find(keyed_id("ref-pill", "refs/heads/feature"))
                .is_some()
                && window
                    .try_find(keyed_id("ref-pill", "refs/heads/release"))
                    .is_some()
        })
        .await;
        cx.update_window(handle, |_, window, cx| {
            window.drag_to(
                keyed_id("ref-pill", "refs/heads/feature"),
                keyed_id("ref-pill", "refs/heads/release"),
                cx,
            )
        })
        .unwrap();
        cx.wait_for(handle, timeout, |window, _| {
            window.try_find("branch-drop-choice").is_some()
        })
        .await;
        // Row 2 of the choices, Create a merge commit, where Git would
        // fast-forward.
        cx.update_window(handle, |_, window, cx| {
            window.click("branch-drop-choice", cx);
            window.press("down", cx);
            window.press("down", cx);
            window.press("enter", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle, |_, window, cx| window.click("dialog-ok", cx))
            .unwrap();
        cx.wait_for(handle, timeout, |_, _| {
            repo.git(&["rev-parse", "release^2"])
                .is_ok_and(|parent| parent.trim() == feature.to_string())
        })
        .await;
        assert_eq!(rev("release^1"), base.to_string());
        assert_eq!(
            repo.git(&["branch", "--show-current"]).unwrap().trim(),
            "release"
        );

        // The target moves while the dialog is open: the switch runs, the
        // merge doesn't.
        cx.wait_for(handle, timeout, |window, _| {
            window.try_find("dialog-ok").is_none()
                && window
                    .try_find(keyed_id("ref-pill", "refs/heads/main"))
                    .is_some()
        })
        .await;
        cx.update_window(handle, |_, window, cx| {
            window.drag_to(
                keyed_id("ref-pill", "refs/heads/feature"),
                keyed_id("ref-pill", "refs/heads/main"),
                cx,
            )
        })
        .unwrap();
        cx.wait_for(handle, timeout, |window, _| {
            window.try_find("dialog-ok").is_some()
        })
        .await;
        repo.git(&["branch", "-f", "main", &other.to_string()])
            .unwrap();
        cx.update_window(handle, |_, window, cx| window.click("dialog-ok", cx))
            .unwrap();
        let repository = cx.update(|cx| workspace.read(cx).repository().cloned().unwrap());
        cx.wait_for(handle, timeout, |_, cx| {
            repo.git(&["branch", "--show-current"]).unwrap().trim() == "main"
                && repository.read(cx).operation().is_none()
        })
        .await;
        assert_eq!(rev("main"), other.to_string());
    }

    #[gpui_kit::test]
    async fn double_clicking_a_branch_pill_switches_to_it(cx: &mut gpui_kit::TestAppContext) {
        use std::time::Duration;

        use gpui_kit::{
            AppContext as _,
            test::{TestAppContextExt as _, TestWindowExt as _},
        };
        use ryft_git::test_support::TestRepo;

        use crate::{
            keyed_id,
            workspace::tests::{init_test_app, open_workspace},
        };

        cx.executor().allow_parking();
        let config_dir = tempfile::tempdir().unwrap();
        cx.update(|cx| init_test_app(config_dir.path(), cx));
        let repo = TestRepo::new().unwrap();
        repo.write("a.txt", "one\n").unwrap();
        repo.commit_all("Base").unwrap();
        let _remote = repo.bare_remote().unwrap();
        repo.git(&["checkout", "-q", "-b", "topic"]).unwrap();
        repo.write("c.txt", "topic\n").unwrap();
        repo.commit_all("Topic").unwrap();
        repo.git(&["push", "-q", "origin", "topic"]).unwrap();
        repo.git(&["checkout", "-q", "main"]).unwrap();
        repo.git(&["branch", "-q", "-D", "topic"]).unwrap();
        repo.git(&["checkout", "-q", "-b", "feature"]).unwrap();
        repo.write("b.txt", "feature\n").unwrap();
        repo.commit_all("Feature").unwrap();
        repo.git(&["checkout", "-q", "main"]).unwrap();
        let current = || repo.git(&["branch", "--show-current"]).unwrap();

        let (handle, _workspace) = open_workspace(&repo, cx);
        let timeout = Duration::from_secs(30);
        let local = keyed_id("ref-pill", "refs/heads/feature");
        let remote = keyed_id("ref-pill", "refs/remotes/origin/topic");
        cx.wait_for(handle, timeout, |window, _| {
            window.try_find(local.clone()).is_some() && window.try_find(remote.clone()).is_some()
        })
        .await;
        cx.update_window(handle, |_, window, cx| {
            window.double_click(local.clone(), cx)
        })
        .unwrap();
        cx.wait_for(handle, timeout, |_, _| current().trim() == "feature")
            .await;

        // A remote branch gets a local branch tracking it.
        cx.update_window(handle, |_, window, cx| {
            window.double_click(remote.clone(), cx)
        })
        .unwrap();
        cx.wait_for(handle, timeout, |_, _| current().trim() == "topic")
            .await;
        assert_eq!(
            repo.git(&["rev-parse", "--abbrev-ref", "topic@{upstream}"])
                .unwrap()
                .trim(),
            "origin/topic"
        );
    }

    #[gpui_kit::test]
    async fn working_tree_changes_keep_the_topology_and_summaries(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::{sync::Arc, time::Duration};

        use gpui_kit::test::{TestAppContextExt as _, TestWindowExt as _};
        use ryft_git::test_support::TestRepo;

        use crate::{
            keyed_id,
            repository::RefreshScope,
            workspace::tests::{init_test_app, open_workspace},
        };

        cx.executor().allow_parking();
        let config_dir = tempfile::tempdir().unwrap();
        cx.update(|cx| init_test_app(config_dir.path(), cx));
        let repo = TestRepo::new().unwrap();
        repo.write("a.txt", "one\n").unwrap();
        repo.commit_all("First").unwrap();
        repo.write("a.txt", "two\n").unwrap();
        let head = repo.commit_all("Second").unwrap();

        let (handle, workspace) = open_workspace(&repo, cx);
        let timeout = Duration::from_secs(30);
        cx.wait_for(handle, timeout, |window, _| {
            window
                .try_find(keyed_id("commit-row", head.to_string()))
                .is_some()
        })
        .await;
        let repository = cx.update(|cx| workspace.read(cx).repository().cloned().unwrap());
        let (topology, loads) = cx.update(|cx| {
            let history = repository.read(cx).history();
            (history.topology.clone().unwrap(), history.topology_loads)
        });
        let refresh_status = |cx: &mut gpui_kit::TestAppContext| {
            cx.update(|cx| {
                repository.update(cx, |repository, cx| {
                    repository.refresh(
                        RefreshScope {
                            refs: false,
                            status: true,
                        },
                        cx,
                    )
                })
            })
        };
        let assert_kept = |cx: &mut gpui_kit::TestAppContext, rows: usize| {
            cx.update(|cx| {
                let history = repository.read(cx).history();
                assert_eq!(history.topology_loads, loads);
                assert!(Arc::ptr_eq(history.topology.as_ref().unwrap(), &topology));
                assert_eq!(history.summary(0).map(|summary| summary.oid), Some(head));
                assert_eq!(history.display_count(), rows);
            })
        };

        repo.write("a.txt", "dirty\n").unwrap();
        refresh_status(cx);
        cx.wait_for(handle, timeout, |window, _| {
            window.try_find("wip-row").is_some()
        })
        .await;
        assert_kept(cx, 3);
        assert_eq!(
            cx.update(|cx| repository.read(cx).selection()),
            Some(Selection::Commit(head))
        );

        cx.update(|cx| {
            repository.update(cx, |repository, cx| repository.select(Selection::Wip, cx))
        });
        repo.write("a.txt", "two\n").unwrap();
        refresh_status(cx);
        cx.wait_for(handle, timeout, |window, _| {
            window.try_find("wip-row").is_none()
        })
        .await;
        assert_kept(cx, 2);
        assert_eq!(
            cx.update(|cx| repository.read(cx).selection()),
            Some(Selection::Commit(head))
        );
    }

    /// What opening a repository of `commits` generated commits and then
    /// selecting its last commit costs.
    struct DeepJump {
        first_paint: std::time::Duration,
        jump: std::time::Duration,
        summaries: usize,
        rows: usize,
        middle_loaded: bool,
    }

    async fn jump_to_the_last_commit(
        commits: usize,
        cx: &mut gpui_kit::TestAppContext,
    ) -> DeepJump {
        use std::time::{Duration, Instant};

        use gpui_kit::test::{TestAppContextExt as _, TestWindowExt as _};
        use ryft_git::test_support::TestRepo;

        use crate::{
            keyed_id,
            workspace::tests::{init_test_app, open_workspace},
        };

        cx.executor().allow_parking();
        let config_dir = tempfile::tempdir().unwrap();
        cx.update(|cx| init_test_app(config_dir.path(), cx));
        let repo = TestRepo::new().unwrap();
        ryft_git::test_support::generate_large_history(repo.workdir(), commits).unwrap();
        let topology = ryft_git::load_topology(repo.workdir(), true).unwrap();
        let head = topology.oids[0];
        let middle = topology.oids[topology.oids.len() / 2];
        let last = *topology.oids.last().unwrap();

        let start = Instant::now();
        let (handle, workspace) = open_workspace(&repo, cx);
        let timeout = Duration::from_secs(300);
        cx.wait_for(handle, timeout, |window, _| {
            window
                .try_find(keyed_id("commit-row", head.to_string()))
                .is_some()
        })
        .await;
        let first_paint = start.elapsed();

        let repository = cx.update(|cx| workspace.read(cx).repository().cloned().unwrap());
        let start = Instant::now();
        cx.update(|cx| {
            repository.update(cx, |repository, cx| {
                repository.select(Selection::Commit(last), cx)
            })
        });
        cx.wait_for(handle, timeout, |window, _| {
            window
                .try_find(keyed_id("commit-row", last.to_string()))
                .is_some()
        })
        .await;
        let jump = start.elapsed();
        cx.update(|cx| {
            let history = repository.read(cx).history();
            DeepJump {
                first_paint,
                jump,
                summaries: history.summary_count(),
                rows: history.display_count(),
                middle_loaded: history.summary_of(middle).is_some(),
            }
        })
    }

    #[gpui_kit::test]
    async fn jumping_far_down_reads_only_the_summaries_around_the_target(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let commits = 6000;
        let result = jump_to_the_last_commit(commits, cx).await;
        assert_eq!(result.rows, commits);
        assert!(!result.middle_loaded);
        assert!(
            result.summaries < 2000,
            "{} summaries held after the jump",
            result.summaries
        );
    }

    #[gpui_kit::test]
    #[ignore = "generates a 100k-commit repository; run with --release -- --ignored"]
    async fn large_history_graph_performance(cx: &mut gpui_kit::TestAppContext) {
        let result = jump_to_the_last_commit(100_000, cx).await;
        println!(
            "first paint {:?}, jump to the last commit {:?}, {} summaries held, {} rows laid out",
            result.first_paint, result.jump, result.summaries, result.rows
        );
    }

    #[test]
    fn relative_dates() {
        let now = Local.with_ymd_and_hms(2026, 3, 12, 14, 32, 0).unwrap();
        let ago = |duration: Duration| relative_date_from(now - duration, now);
        assert_eq!(ago(Duration::seconds(20)), "now");
        assert_eq!(ago(Duration::minutes(5)), "5 min ago");
        assert_eq!(ago(Duration::hours(1)), "1 hour ago");
        assert_eq!(ago(Duration::hours(3)), "3 hours ago");
        assert_eq!(ago(Duration::hours(20)), "yesterday");
        assert_eq!(ago(Duration::days(3)), "3 days ago");
        assert_eq!(ago(Duration::days(20)), "20 Feb");
        assert_eq!(ago(Duration::days(400)), "5 Feb 2025");
    }
}
