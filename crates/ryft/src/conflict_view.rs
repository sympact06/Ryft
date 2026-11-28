use std::{collections::HashMap, path::Path, sync::Arc};

use crate::{
    ResultExt as _,
    dialogs::{self, Confirmation},
    keyed_id,
    repository::{FileSource, OpenFile, Repository},
};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IconName, ResizableState, Sizable as _, StyledExt as _,
    button::{Button, ButtonVariants as _},
    diff::DiffFile,
    h_flex,
    input::{Editor, EditorState, InputEvent},
    resizable_panel,
    spinner::Spinner,
    v_flex, v_resizable,
};
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, Hsla, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, SharedString, StatefulInteractiveElement as _, Styled as _,
    Subscription, Task, Window, div, prelude::FluentBuilder as _, px,
};
use ryft_git::{
    ConflictChoice, ConflictMarkerError, ConflictRegion, ConflictSide, Operation, SequenceState,
    conflict_replacement, parse_conflict_markers,
};
use ryft_telemetry::{
    Event,
    event::{ConflictChoice as TelemetryChoice, View},
};

fn record_choice(choice: TelemetryChoice, cx: &mut App) {
    crate::telemetry::record(cx, Event::ConflictChoice { choice });
}

const MAX_MERGE_BYTES: usize = 4 * 1024 * 1024;
const MAX_MERGE_LINES: usize = 50_000;
const NOT_TEXT: &str = "This file isn't text, so Ryft can't merge it here.";
const TOO_LARGE: &str = "This file is too large to merge in Ryft.";
const DELETED: &str = "This file was deleted on one side. Mark Resolved keeps it deleted; Use Ours or Use Theirs restores that side.";

enum ConflictContent {
    Loading,
    Ready,
    Unsupported(SharedString),
    Error(SharedString),
}

enum LoadedFile {
    Text(String),
    Unsupported(&'static str),
}

/// Unsaved editor text, kept only while the file on disk still holds `base`.
struct Draft {
    base: String,
    text: String,
}

fn read_conflict_file(path: &Path) -> std::io::Result<LoadedFile> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(LoadedFile::Unsupported(DELETED));
        }
        Err(error) => return Err(error),
    };
    if bytes.len() > MAX_MERGE_BYTES {
        return Ok(LoadedFile::Unsupported(TOO_LARGE));
    }
    if bytes.contains(&0) {
        return Ok(LoadedFile::Unsupported(NOT_TEXT));
    }
    let Ok(text) = String::from_utf8(bytes) else {
        return Ok(LoadedFile::Unsupported(NOT_TEXT));
    };
    if text.split_inclusive('\n').count() > MAX_MERGE_LINES {
        return Ok(LoadedFile::Unsupported(TOO_LARGE));
    }
    Ok(LoadedFile::Text(text))
}

/// Resolves one conflicted file: each conflict block side by side with
/// buttons to pick a side, above the freely editable merged result.
pub struct ConflictView {
    repository: Entity<Repository>,
    editor: Entity<EditorState>,
    path: Option<String>,
    loaded_text: String,
    crlf: bool,
    loaded_status: usize,
    /// The editor text `regions` was parsed from.
    parsed_text: SharedString,
    regions: Result<Vec<ConflictRegion>, ConflictMarkerError>,
    /// The 1-based line each region starts on.
    region_lines: Vec<usize>,
    content: ConflictContent,
    drafts: HashMap<String, Draft>,
    split: Entity<ResizableState>,
    generation: u64,
    load_task: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl ConflictView {
    pub fn new(
        repository: Entity<Repository>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let editor = cx.new(|cx| EditorState::new(window, cx));
        let subscriptions = vec![
            cx.observe_in(&repository, window, |this, _, window, cx| {
                this.sync(window, cx)
            }),
            cx.subscribe_in(&editor, window, |this, _, event: &InputEvent, _, cx| {
                if let InputEvent::Change = event {
                    this.reparse(cx);
                }
            }),
        ];
        let mut view = Self {
            repository,
            editor,
            path: None,
            loaded_text: String::new(),
            crlf: false,
            loaded_status: 0,
            parsed_text: SharedString::default(),
            regions: Ok(Vec::new()),
            region_lines: Vec::new(),
            content: ConflictContent::Loading,
            drafts: HashMap::new(),
            split: cx.new(|_| ResizableState::default()),
            generation: 0,
            load_task: Task::ready(()),
            _subscriptions: subscriptions,
        };
        view.sync(window, cx);
        view
    }

    fn sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let repository = self.repository.read(cx);
        let sequence_finished = matches!(
            repository.snapshot().map(|snapshot| &snapshot.state),
            Some(SequenceState::Clean)
        );
        let status = repository.status().clone();
        let open = repository
            .open_file()
            .filter(|open| open.source == FileSource::Conflict)
            .map(|open| open.path.clone());
        match open {
            Some(path) if self.path.as_deref() != Some(path.as_str()) => {
                if self.path.is_none() {
                    crate::telemetry::view_opened(View::ConflictEditor, cx);
                }
                self.keep_draft(cx);
                self.path = Some(path.clone());
                self.loaded_status = Arc::as_ptr(&status) as usize;
                self.load(path, window, cx);
            }
            Some(path) => {
                let refreshed = Arc::as_ptr(&status) as usize != self.loaded_status;
                if refreshed && !status.conflicted.iter().any(|entry| entry.path == path) {
                    self.repository
                        .update(cx, |repository, cx| repository.set_open_file(None, cx));
                }
            }
            None => {
                if self.path.is_some() {
                    self.keep_draft(cx);
                    self.forget_file();
                }
            }
        }
        if sequence_finished {
            self.drafts.clear();
        }
    }

    /// Remembers unsaved edits of the shown file for when it is reopened.
    fn keep_draft(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.path.clone() else {
            return;
        };
        if !matches!(self.content, ConflictContent::Ready) {
            return;
        }
        let text = self.editor.read(cx).value().to_string();
        if text != self.loaded_text {
            self.drafts.insert(
                path,
                Draft {
                    base: self.loaded_text.clone(),
                    text,
                },
            );
        }
    }

    fn forget_file(&mut self) {
        self.path = None;
        self.generation += 1;
        self.load_task = Task::ready(());
        self.content = ConflictContent::Loading;
    }

    /// Opens the shown file in the merge tool, then shows what the tool left
    /// when the file is still conflicted.
    fn open_merge_tool(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = self.path.clone() else {
            return;
        };
        let repository = self.repository.clone();
        record_choice(TelemetryChoice::ExternalTool, cx);
        crate::external_tools::open_merge_tool(
            &repository,
            path.clone(),
            window,
            cx,
            move |this, window, cx| {
                let conflicted = this
                    .repository
                    .read(cx)
                    .status()
                    .conflicted
                    .iter()
                    .any(|entry| entry.path == path);
                if conflicted && this.path.as_deref() == Some(path.as_str()) {
                    this.load(path, window, cx);
                }
            },
        );
    }

    fn load(&mut self, path: String, window: &mut Window, cx: &mut Context<Self>) {
        self.generation += 1;
        let generation = self.generation;
        self.content = ConflictContent::Loading;
        self.regions = Ok(Vec::new());
        self.region_lines.clear();
        let full_path = self.repository.read(cx).workdir().join(&path);
        let task = cx.background_spawn(async move { read_conflict_file(&full_path) });
        self.load_task = cx.spawn_in(window, async move |this, cx| {
            let loaded = task.await;
            this.update_in(cx, |this, window, cx| {
                if this.generation != generation {
                    return;
                }
                this.install(path, loaded, window, cx);
                cx.notify();
            })
            .log_err();
        });
        cx.notify();
    }

    fn install(
        &mut self,
        path: String,
        loaded: std::io::Result<LoadedFile>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match loaded {
            Ok(LoadedFile::Text(text)) => {
                self.crlf = text.contains("\r\n");
                let value = match self.drafts.remove(&path) {
                    Some(draft) if draft.base == text => draft.text,
                    _ => text.clone(),
                };
                self.loaded_text = text;
                let language = DiffFile::unchanged(path, "").language();
                self.editor.update(cx, |editor, cx| {
                    editor.set_highlighter(language, cx);
                    editor.set_value(value, window, cx);
                });
                self.content = ConflictContent::Ready;
                self.reparse(cx);
            }
            Ok(LoadedFile::Unsupported(message)) => {
                self.loaded_text.clear();
                self.content = ConflictContent::Unsupported(message.into());
            }
            Err(error) => {
                self.loaded_text.clear();
                self.content =
                    ConflictContent::Error(format!("Couldn't read {path}: {error}").into());
            }
        }
    }

    fn reparse(&mut self, cx: &mut Context<Self>) {
        let text = self.editor.read(cx).value();
        self.regions = parse_conflict_markers(&text);
        self.region_lines.clear();
        if let Ok(regions) = &self.regions {
            let mut line = 1;
            let mut counted = 0;
            for region in regions {
                line += text[counted..region.range.start].matches('\n').count();
                counted = region.range.start;
                self.region_lines.push(line);
            }
        }
        self.parsed_text = text;
        cx.notify();
    }

    fn choose(
        &mut self,
        index: usize,
        choice: ConflictChoice,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        record_choice(
            match choice {
                ConflictChoice::Ours => TelemetryChoice::Ours,
                ConflictChoice::Theirs => TelemetryChoice::Theirs,
                ConflictChoice::Both => TelemetryChoice::Both,
            },
            cx,
        );
        let text = self.editor.read(cx).value();
        let Ok(regions) = parse_conflict_markers(&text) else {
            return;
        };
        let Some(region) = regions.get(index) else {
            return;
        };
        let replacement = conflict_replacement(&text, region, choice);
        let range = region.range.clone();
        self.editor.update(cx, |editor, cx| {
            editor.set_selected_range(range, cx);
            editor.replace(replacement, window, cx);
        });
    }

    fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.repository
            .update(cx, |repository, cx| repository.set_open_file(None, cx));
        window.dispatch_action(Box::new(crate::graph_view::FocusGraph), cx);
    }

    fn conflicted_paths(&self, cx: &Context<Self>) -> Vec<String> {
        self.repository
            .read(cx)
            .status()
            .conflicted
            .iter()
            .map(|entry| entry.path.clone())
            .collect()
    }

    fn step_file(&mut self, delta: isize, cx: &mut Context<Self>) {
        let paths = self.conflicted_paths(cx);
        let Some(current) = paths
            .iter()
            .position(|path| Some(path.as_str()) == self.path.as_deref())
        else {
            return;
        };
        let count = paths.len() as isize;
        let next = (current as isize + delta).rem_euclid(count) as usize;
        let open = OpenFile {
            source: FileSource::Conflict,
            path: paths[next].clone(),
            force: false,
        };
        self.repository.update(cx, |repository, cx| {
            repository.set_open_file(Some(open), cx)
        });
    }

    /// Runs the operation that resolves `path`, then shows its staged result,
    /// since the file leaves the conflicted list.
    fn resolve(&mut self, path: String, operation: Operation, cx: &mut Context<Self>) {
        self.drafts.remove(&path);
        self.forget_file();
        self.repository.update(cx, |repository, cx| {
            repository.run(operation, cx);
            repository.set_open_file(
                Some(OpenFile {
                    source: FileSource::Staged,
                    path,
                    force: false,
                }),
                cx,
            );
        });
    }

    fn take_side(&mut self, side: ConflictSide, cx: &mut Context<Self>) {
        let Some(path) = self.path.clone() else {
            return;
        };
        record_choice(
            match side {
                ConflictSide::Ours => TelemetryChoice::Ours,
                ConflictSide::Theirs => TelemetryChoice::Theirs,
            },
            cx,
        );
        let operation = Operation::TakeSide {
            path: path.clone(),
            side,
        };
        self.resolve(path, operation, cx);
    }

    fn can_mark_resolved(&self) -> bool {
        match &self.content {
            ConflictContent::Ready => matches!(&self.regions, Ok(regions) if regions.is_empty()),
            ConflictContent::Unsupported(_) => true,
            ConflictContent::Loading | ConflictContent::Error(_) => false,
        }
    }

    /// Writes the merged result and stages it. A file that changed on disk
    /// since it was loaded is only overwritten after confirmation.
    fn mark_resolved(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = self.path.clone() else {
            return;
        };
        if !self.can_mark_resolved() {
            return;
        }
        if let ConflictContent::Unsupported(_) = self.content {
            let operation = Operation::MarkResolved(vec![path.clone()]);
            self.resolve(path, operation, cx);
            return;
        }
        let mut text = self.editor.read(cx).value().to_string();
        if self.crlf {
            text = text.replace("\r\n", "\n").replace('\n', "\r\n");
        }
        let full_path = self.repository.read(cx).workdir().join(&path);
        let loaded_text = self.loaded_text.clone();
        let check = cx.background_spawn({
            let text = text.clone();
            async move {
                std::fs::read(&full_path)
                    .is_ok_and(|bytes| bytes == loaded_text.as_bytes() || bytes == text.as_bytes())
            }
        });
        cx.spawn_in(window, async move |this, cx| {
            let unchanged = check.await;
            this.update_in(cx, |this, window, cx| {
                if unchanged {
                    this.write_and_resolve(path, text, cx);
                    return;
                }
                let view = cx.entity().downgrade();
                dialogs::confirm(
                    Confirmation::new(
                        format!("{path} changed on disk. Overwrite it?"),
                        "Overwrite",
                    )
                    .danger(),
                    move |_, cx| {
                        let (path, text) = (path.clone(), text.clone());
                        view.update(cx, |this, cx| this.write_and_resolve(path, text, cx))
                            .log_err();
                    },
                    window,
                    cx,
                );
            })
            .log_err();
        })
        .detach();
    }

    fn write_and_resolve(&mut self, path: String, text: String, cx: &mut Context<Self>) {
        let full_path = self.repository.read(cx).workdir().join(&path);
        let write = cx.background_spawn(async move { std::fs::write(full_path, text) });
        cx.spawn(async move |this, cx| {
            let written = write.await;
            this.update(cx, |this, cx| match written {
                Ok(()) => {
                    let operation = Operation::MarkResolved(vec![path.clone()]);
                    this.resolve(path, operation, cx);
                }
                Err(error) => {
                    this.content =
                        ConflictContent::Error(format!("Couldn't write {path}: {error}").into());
                    cx.notify();
                }
            })
            .log_err();
        })
        .detach();
    }

    #[cfg(test)]
    pub(crate) fn result_text(&self, cx: &gpui_kit::App) -> String {
        self.editor.read(cx).value().to_string()
    }

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let path: SharedString = self.path.clone().unwrap_or_default().into();
        let file_count = self.conflicted_paths(cx).len();
        h_flex()
            .flex_none()
            .h_10()
            .px_2()
            .gap_2()
            .border_b_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().list_head)
            .child(
                Button::new("conflict-back")
                    .ghost()
                    .small()
                    .icon(IconName::ArrowLeft)
                    .label("Back")
                    .on_click(cx.listener(|this, _, window, cx| this.close(window, cx))),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_sm()
                    .font_family(cx.theme().mono_font_family.clone())
                    .child(path),
            )
            .child(
                h_flex()
                    .gap_1()
                    .child(
                        Button::new("conflict-previous-file")
                            .ghost()
                            .small()
                            .icon(IconName::ChevronLeft)
                            .tooltip("Previous conflicted file")
                            .disabled(file_count < 2)
                            .on_click(cx.listener(|this, _, _, cx| this.step_file(-1, cx))),
                    )
                    .child(
                        Button::new("conflict-next-file")
                            .ghost()
                            .small()
                            .icon(IconName::ChevronRight)
                            .tooltip("Next conflicted file")
                            .disabled(file_count < 2)
                            .on_click(cx.listener(|this, _, _, cx| this.step_file(1, cx))),
                    ),
            )
            .child(
                Button::new("conflict-merge-tool")
                    .small()
                    .outline()
                    .label("Merge Tool")
                    .tooltip("Resolve this file in the merge tool from your Git configuration")
                    .on_click(cx.listener(|this, _, window, cx| this.open_merge_tool(window, cx))),
            )
            .child(
                Button::new("conflict-use-ours")
                    .small()
                    .outline()
                    .label("Use Ours")
                    .on_click(cx.listener(|this, _, _, cx| this.take_side(ConflictSide::Ours, cx))),
            )
            .child(
                Button::new("conflict-use-theirs")
                    .small()
                    .outline()
                    .label("Use Theirs")
                    .on_click(
                        cx.listener(|this, _, _, cx| this.take_side(ConflictSide::Theirs, cx)),
                    ),
            )
            .child(
                Button::new("conflict-mark-resolved")
                    .small()
                    .primary()
                    .label("Mark Resolved")
                    .disabled(!self.can_mark_resolved())
                    .tooltip("Resolve every conflict above first")
                    .on_click(cx.listener(|this, _, window, cx| this.mark_resolved(window, cx))),
            )
    }

    fn render_side(
        id: gpui_kit::ElementId,
        title: String,
        text: &str,
        background: Hsla,
        cx: &App,
    ) -> impl IntoElement {
        let body = if text.is_empty() {
            div()
                .text_color(cx.theme().muted_foreground)
                .child("(nothing)")
        } else {
            let shown = text
                .strip_suffix('\n')
                .map(|text| text.strip_suffix('\r').unwrap_or(text))
                .unwrap_or(text);
            div().child(SharedString::from(shown.to_string()))
        };
        v_flex()
            .flex_1()
            .min_w_0()
            .gap_1()
            .p_2()
            .rounded_md()
            .bg(background)
            .child(div().text_xs().font_semibold().truncate().child(title))
            .child(
                div()
                    .id(id)
                    .max_h(px(240.))
                    .overflow_y_scroll()
                    .text_xs()
                    .font_family(cx.theme().mono_font_family.clone())
                    .child(body),
            )
    }

    fn render_blocks(&self, cx: &mut Context<Self>) -> AnyElement {
        let regions = match &self.regions {
            Ok(regions) if regions.is_empty() => {
                return crate::ui::empty_state(
                    gpui_kit::assets::IconName::Check,
                    "No conflicts left",
                    "Check the result below, then Mark Resolved.",
                )
                .into_any_element();
            }
            Ok(regions) => regions,
            Err(error) => {
                return v_flex()
                    .size_full()
                    .items_center()
                    .justify_center()
                    .gap_1()
                    .child(div().text_color(cx.theme().danger).child(error.to_string()))
                    .child(
                        div()
                            .text_sm()
                            .text_color(cx.theme().muted_foreground)
                            .child("Fix the markers in the result below."),
                    )
                    .into_any_element();
            }
        };
        let text = self.parsed_text.clone();
        let count = regions.len();
        let ours_background = cx.theme().success.opacity(0.08);
        let theirs_background = cx.theme().info.opacity(0.08);
        let mut cards = Vec::with_capacity(count);
        for (index, region) in regions.iter().enumerate() {
            let key = index.to_string();
            let line = self.region_lines.get(index).copied().unwrap_or(1);
            let ours = Self::render_side(
                keyed_id("conflict-ours-text", key.clone()),
                format!("Ours · {}", region.ours_label),
                &text[region.ours.clone()],
                ours_background,
                cx,
            );
            let theirs = Self::render_side(
                keyed_id("conflict-theirs-text", key.clone()),
                format!("Theirs · {}", region.theirs_label),
                &text[region.theirs.clone()],
                theirs_background,
                cx,
            );
            let choice_button = |name: &'static str, label: &'static str, choice| {
                Button::new(keyed_id(name, key.clone()))
                    .small()
                    .outline()
                    .label(label)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.choose(index, choice, window, cx)
                    }))
            };
            cards.push(
                v_flex()
                    .gap_2()
                    .p_2()
                    .border_1()
                    .border_color(cx.theme().border)
                    .rounded_md()
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                div().flex_1().text_sm().font_semibold().child(format!(
                                    "Conflict {} of {count} · line {line}",
                                    index + 1
                                )),
                            )
                            .child(choice_button(
                                "conflict-block-ours",
                                "Use Ours",
                                ConflictChoice::Ours,
                            ))
                            .child(choice_button(
                                "conflict-block-theirs",
                                "Use Theirs",
                                ConflictChoice::Theirs,
                            ))
                            .child(choice_button(
                                "conflict-block-both",
                                "Use Both",
                                ConflictChoice::Both,
                            )),
                    )
                    .child(h_flex().items_start().gap_2().child(ours).child(theirs)),
            );
        }
        v_flex()
            .id("conflict-blocks")
            .size_full()
            .overflow_y_scroll()
            .gap_2()
            .p_2()
            .children(cards)
            .into_any_element()
    }

    fn render_body(&self, cx: &mut Context<Self>) -> AnyElement {
        let centered = || v_flex().size_full().items_center().justify_center().gap_3();
        let message = match &self.content {
            ConflictContent::Loading => return centered().child(Spinner::new()).into_any_element(),
            ConflictContent::Unsupported(message) | ConflictContent::Error(message) => {
                message.clone()
            }
            ConflictContent::Ready => {
                return v_resizable("conflict-panes")
                    .with_state(&self.split)
                    .child(
                        resizable_panel()
                            .size_range(px(120.)..px(4000.))
                            .child(self.render_blocks(cx)),
                    )
                    .child(
                        resizable_panel().child(
                            v_flex()
                                .size_full()
                                .gap_1()
                                .pt_2()
                                .child(
                                    div()
                                        .px_2()
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground)
                                        .child("Result"),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_h_0()
                                        .child(Editor::new(&self.editor).size_full()),
                                ),
                        ),
                    )
                    .into_any_element();
            }
        };
        let full_path = self
            .path
            .as_ref()
            .map(|path| self.repository.read(cx).workdir().join(path));
        centered()
            .child(
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(message),
            )
            .when_some(full_path, |this, full_path| {
                this.child(
                    Button::new("conflict-open-file")
                        .outline()
                        .label("Open in Editor")
                        .on_click(move |_, _, cx| {
                            record_choice(TelemetryChoice::Editor, cx);
                            cx.open_with_system(&full_path)
                        }),
                )
            })
            .into_any_element()
    }
}

impl Render for ConflictView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .id("conflict-view")
            .key_context("ConflictView")
            .size_full()
            .min_w_0()
            .bg(cx.theme().background)
            .child(self.render_header(cx))
            .child(div().flex_1().min_h_0().p_2().child(self.render_body(cx)))
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use gpui_kit::{
        AppContext as _, TestAppContext,
        test::{TestAppContextExt as _, TestWindowExt as _},
    };
    use ryft_git::{Operation, test_support::TestRepo};

    use crate::{
        keyed_id,
        workspace::tests::{init_test_app, open_workspace},
    };

    #[gpui_kit::test]
    async fn block_choice_resolves_the_file(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let config_dir = tempfile::tempdir().unwrap();
        cx.update(|cx| init_test_app(config_dir.path(), cx));
        let repo = TestRepo::new().unwrap();
        repo.write("f.txt", "one\nbase\nthree\n").unwrap();
        repo.commit_all("Base").unwrap();
        repo.git(&["switch", "-q", "-c", "other"]).unwrap();
        repo.write("f.txt", "one\ntheirs\nthree\n").unwrap();
        repo.commit_all("Theirs").unwrap();
        repo.git(&["switch", "-q", "main"]).unwrap();
        repo.write("f.txt", "one\nours\nthree\n").unwrap();
        let head = repo.commit_all("Ours").unwrap();

        let (handle, workspace) = open_workspace(&repo, cx);
        let timeout = Duration::from_secs(30);
        cx.wait_for(handle, timeout, |window, _| {
            window
                .try_find(keyed_id("commit-row", head.to_string()))
                .is_some()
        })
        .await;
        let repository = cx.update(|cx| workspace.read(cx).repository().cloned().unwrap());
        cx.update(|cx| {
            repository.update(cx, |repository, cx| {
                repository.run(
                    Operation::Merge {
                        reference: "other".into(),
                    },
                    cx,
                )
            })
        });
        cx.wait_for(handle, timeout, |window, _| {
            window.try_find("wip-row").is_some()
        })
        .await;
        cx.update_window(handle, |_, window, cx| window.click("wip-row", cx))
            .unwrap();
        cx.wait_for(handle, timeout, |window, _| {
            window
                .try_find(keyed_id("conflicted-row", "f.txt"))
                .is_some()
        })
        .await;
        assert!(cx.update(|cx| {
            repository
                .read(cx)
                .status()
                .conflicted
                .iter()
                .any(|entry| entry.path == "f.txt")
        }));
        cx.update_window(handle, |_, window, cx| {
            window.click(keyed_id("conflicted-row", "f.txt"), cx)
        })
        .unwrap();
        cx.wait_for(handle, timeout, |window, _| {
            window
                .try_find(keyed_id("conflict-block-theirs", "0"))
                .is_some()
        })
        .await;
        cx.update_window(handle, |_, window, cx| {
            window.click(keyed_id("conflict-block-theirs", "0"), cx)
        })
        .unwrap();
        cx.wait_for(handle, timeout, |window, _| {
            window.find("conflict-mark-resolved").disabled() != Some(true)
        })
        .await;
        let conflict = cx.update(|cx| workspace.read(cx).conflict_view().cloned().unwrap());
        // Git for Windows checks files out with CRLF (core.autocrlf), which
        // the editor and Mark Resolved keep.
        let unix_text = |text: String| text.replace("\r\n", "\n");
        assert_eq!(
            unix_text(cx.update(|cx| conflict.read(cx).result_text(cx))),
            "one\ntheirs\nthree\n"
        );
        cx.update_window(handle, |_, window, cx| {
            window.click("conflict-mark-resolved", cx)
        })
        .unwrap();
        cx.wait_for(handle, timeout, |_, cx| {
            repository.read(cx).status().conflicted.is_empty()
                && repository
                    .read(cx)
                    .status()
                    .staged
                    .iter()
                    .any(|entry| entry.path == "f.txt")
        })
        .await;
        assert_eq!(
            unix_text(repo.read("f.txt").unwrap()),
            "one\ntheirs\nthree\n"
        );
    }
}
