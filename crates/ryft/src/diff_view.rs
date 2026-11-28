use std::{collections::HashMap, ops::RangeInclusive, rc::Rc, sync::Arc};

use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IconName, Selectable as _, Sizable as _, StyledExt as _,
    button::{Button, ButtonGroup, ButtonVariants as _},
    diff::{
        Diff, DiffAnnotation, DiffFile, DiffGutterMarker, DiffInlineUnit, DiffLinePosition,
        DiffLineRange, DiffMode, DiffSide, DiffState,
    },
    h_flex,
    spinner::Spinner,
    v_flex,
};
use gpui_kit::{
    App, AppContext as _, Context, ElementId, Entity, FocusHandle, Image, ImageFormat,
    InteractiveElement as _, IntoElement, KeyBinding, ObjectFit, ParentElement as _, Render,
    SharedString, Styled as _, StyledImage as _, Subscription, Task, Window, div, img,
    prelude::FluentBuilder as _,
};
use ryft_config::{DiffInlineHighlight, DiffLayout};
use ryft_git::{
    ChangeKind, FilePatch, GitError, ImageKind, Operation, ParsedPatch, PatchKind, PatchLine,
    PatchOptions, PatchScope, commit_file_patch, compare_file_patch, parse_patch, partial_patch,
    staged_file_patch, unstaged_file_patch,
};
use ryft_github::ReviewSide;

use crate::{
    ResultExt as _,
    github::{GitHubRepository, PullPatch},
    keyed_id,
    repository::{FileSource, OpenFile, Repository, RepositoryEvent},
    workspace::AppServices,
};

gpui_kit::actions!(
    ryft,
    [
        CloseDiff,
        NextFile,
        PreviousFile,
        NextChange,
        PreviousChange
    ]
);

pub fn init(cx: &mut App) {
    let context = Some("DiffView");
    cx.bind_keys([
        KeyBinding::new("escape", CloseDiff, context),
        KeyBinding::new("]", NextFile, context),
        KeyBinding::new("[", PreviousFile, context),
        KeyBinding::new("n", NextChange, context),
        KeyBinding::new("shift-n", PreviousChange, context),
    ]);
}

enum Content {
    Loading,
    Ready,
    Empty,
    TooLarge(usize),
    Lfs,
    Image {
        old: Option<ImagePane>,
        new: Option<ImagePane>,
    },
    Error(SharedString),
}

struct ImagePane {
    image: Arc<Image>,
    bytes: usize,
}

impl ImagePane {
    fn new(kind: ImageKind, bytes: Option<Vec<u8>>) -> Option<ImagePane> {
        let bytes = bytes?;
        Some(ImagePane {
            bytes: bytes.len(),
            image: Arc::new(Image::from_bytes(image_format(kind), bytes)),
        })
    }
}

pub(crate) fn image_format(kind: ImageKind) -> ImageFormat {
    match kind {
        ImageKind::Png => ImageFormat::Png,
        ImageKind::Jpeg => ImageFormat::Jpeg,
        ImageKind::Gif => ImageFormat::Gif,
        ImageKind::Webp => ImageFormat::Webp,
        ImageKind::Bmp => ImageFormat::Bmp,
        ImageKind::Tiff => ImageFormat::Tiff,
        ImageKind::Ico => ImageFormat::Ico,
    }
}

fn inline_unit(highlight: DiffInlineHighlight) -> Option<DiffInlineUnit> {
    match highlight {
        DiffInlineHighlight::Words => Some(DiffInlineUnit::Word),
        DiffInlineHighlight::Characters => Some(DiffInlineUnit::Character),
        DiffInlineHighlight::Off => None,
    }
}

pub(crate) fn format_size(bytes: usize) -> String {
    const KILOBYTE: f64 = 1024.;
    let size = bytes as f64;
    if size >= KILOBYTE * KILOBYTE {
        format!("{:.1} MB", size / (KILOBYTE * KILOBYTE))
    } else if size >= KILOBYTE {
        format!("{:.1} KB", size / KILOBYTE)
    } else {
        format!("{bytes} bytes")
    }
}

const LINES_NEED_WHITESPACE: &str = "Turn off Ignore Whitespace to stage lines";

/// A loaded patch, ready to show: everything that scales with the patch is
/// built by the background load, so installing it only assigns.
enum Prepared {
    Lfs,
    TooLarge(usize),
    Image {
        kind: ImageKind,
        old: Option<Vec<u8>>,
        new: Option<Vec<u8>>,
    },
    Empty,
    Text {
        files: Vec<DiffFile>,
        patch: StagingPatch,
    },
    Error(String),
}

/// Parses `patch` for display and for staging.
fn prepare(patch: FilePatch) -> Prepared {
    match patch {
        FilePatch::TooLarge { bytes } => Prepared::TooLarge(bytes),
        FilePatch::Image { kind, old, new } => Prepared::Image { kind, old, new },
        FilePatch::Text(bytes) if bytes.trim_ascii().is_empty() => Prepared::Empty,
        // The decoded text is for display only; staging hunks and lines
        // works on the exact bytes.
        FilePatch::Text(bytes) => match DiffFile::parse(&String::from_utf8_lossy(&bytes)) {
            Ok(files) => Prepared::Text {
                files,
                patch: StagingPatch::new(parse_patch(&bytes)),
            },
            Err(error) => Prepared::Error(error.to_string()),
        },
    }
}

/// A patch for staging hunks and lines, with the display order of its lines
/// indexed once, so a selection of any size is resolved in one pass.
struct StagingPatch {
    parsed: ParsedPatch,
    /// The display order of each line, counting every line of every hunk, by
    /// its number on the original side.
    original_order: HashMap<u32, usize>,
    /// The same by the line's number on the modified side.
    modified_order: HashMap<u32, usize>,
}

impl StagingPatch {
    fn new(parsed: ParsedPatch) -> StagingPatch {
        let lines = parsed.hunks.iter().map(|hunk| hunk.lines.len()).sum();
        let mut original_order = HashMap::with_capacity(lines);
        let mut modified_order = HashMap::with_capacity(lines);
        let all_lines = parsed.hunks.iter().flat_map(|hunk| &hunk.lines);
        for (order, line) in all_lines.enumerate() {
            if let Some(number) = line.old_line {
                original_order.entry(number).or_insert(order);
            }
            if let Some(number) = line.new_line {
                modified_order.entry(number).or_insert(order);
            }
        }
        StagingPatch {
            parsed,
            original_order,
            modified_order,
        }
    }

    fn position(&self, side: DiffSide, number: usize) -> Option<usize> {
        let number = u32::try_from(number).ok()?;
        let order = match side {
            DiffSide::Original => &self.original_order,
            DiffSide::Modified => &self.modified_order,
        };
        order.get(&number).copied()
    }

    /// The display order of `line`. Each side numbers its lines in
    /// increasing order, so either number names exactly one line.
    fn line_order(&self, line: &PatchLine) -> Option<usize> {
        match (line.old_line, line.new_line) {
            (Some(old), _) => self.original_order.get(&old).copied(),
            (None, Some(new)) => self.modified_order.get(&new).copied(),
            (None, None) => None,
        }
    }

    /// The display-order span from the first to the last selected line.
    fn selected_span(&self, range: &DiffLineRange) -> Option<RangeInclusive<usize>> {
        let start = self.position(range.side(), range.start())?;
        let end = self.position(range.end_side(), range.end())?;
        Some(start.min(end)..=start.max(end))
    }

    /// The patch of the changed lines in `range`, as `partial_patch` builds it.
    fn selected_lines_patch(&self, range: &DiffLineRange, reverse: bool) -> Option<Vec<u8>> {
        let span = self.selected_span(range);
        partial_patch(&self.parsed, reverse, |_, line| {
            span.as_ref().is_some_and(|span| {
                self.line_order(line)
                    .is_some_and(|order| span.contains(&order))
            })
        })
    }
}

/// The gutter buttons that stage or unstage hunks, built once per loaded
/// patch rather than on every frame.
struct HunkMarkers {
    kind: PatchKind,
    markers: Rc<[DiffGutterMarker]>,
    hunks: Rc<HashMap<ElementId, usize>>,
}

/// One gutter button at the first changed line of every hunk.
fn hunk_markers(patch: &ParsedPatch, path: &SharedString, kind: PatchKind) -> HunkMarkers {
    let label = match kind {
        PatchKind::Stage => "Stage hunk",
        _ => "Unstage hunk",
    };
    let mut hunks = HashMap::new();
    let markers = patch
        .hunks
        .iter()
        .enumerate()
        .filter_map(|(index, hunk)| {
            let change = hunk.first_change()?;
            let position = match (change.origin, change.old_line, change.new_line) {
                ('-', Some(old), _) => {
                    DiffLinePosition::new(path.clone(), DiffSide::Original, old as usize)
                }
                (_, _, Some(new)) => {
                    DiffLinePosition::new(path.clone(), DiffSide::Modified, new as usize)
                }
                _ => return None,
            };
            let id = keyed_id("hunk-marker", index.to_string());
            hunks.insert(id.clone(), index);
            Some(DiffGutterMarker::new(id, position).with_label(label))
        })
        .collect();
    HunkMarkers {
        kind,
        markers,
        hunks: Rc::new(hunks),
    }
}

/// What the file list `source`'s files came from says about renames of
/// `path`. Those lists were built with rename detection, so a file they
/// don't show as renamed can be diffed on its own.
fn patch_scope(repository: &Repository, source: FileSource, path: &str) -> PatchScope {
    let changed = |files: &[ryft_git::ChangedFile]| {
        files
            .iter()
            .find(|file| file.path == path)
            .map(|file| (file.kind, file.old_path.clone()))
    };
    let entry = |entries: &[ryft_git::StatusEntry]| {
        entries
            .iter()
            .find(|entry| entry.path == path)
            .map(|entry| (entry.kind, entry.old_path.clone()))
    };
    let found = match source {
        FileSource::Commit(oid) | FileSource::Stash(oid) => repository
            .details()
            .details
            .as_ref()
            .filter(|details| details.oid == oid)
            .and_then(|details| changed(&details.files)),
        FileSource::Compare { base, target } => repository
            .compare()
            .details
            .as_ref()
            // The rename metadata must come from the same two trees as the
            // patch: the comparison's starting point, not the chosen base.
            .filter(|details| details.from().oid == base && details.target.oid == target)
            .and_then(|details| changed(&details.files)),
        FileSource::Staged => entry(&repository.status().staged),
        FileSource::Unstaged => entry(&repository.status().unstaged),
        FileSource::Conflict | FileSource::PullRequest(_) => None,
    };
    found.map_or(PatchScope::Tree, |(kind, old_path)| {
        listed_scope(kind, old_path)
    })
}

/// The scope of a file a rename-detecting file list shows as `kind`.
fn listed_scope(kind: ChangeKind, old_path: Option<String>) -> PatchScope {
    match (kind, old_path) {
        (ChangeKind::Renamed, Some(old_path)) => PatchScope::RenamedFrom(old_path),
        (ChangeKind::Renamed, None) => PatchScope::Tree,
        _ => PatchScope::File,
    }
}

pub struct DiffView {
    repository: Entity<Repository>,
    github: Entity<GitHubRepository>,
    state: Entity<DiffState>,
    focus_handle: FocusHandle,
    loaded_for: Option<OpenFile>,
    loaded_status: usize,
    /// Whether the loaded patch hides whitespace changes. Such a patch
    /// doesn't match the index, so lines can't be staged from it.
    loaded_ignore_whitespace: bool,
    /// The pull request files a pull request diff was loaded from.
    loaded_pull_files: usize,
    content: Content,
    generation: u64,
    /// The loaded patch, for staging hunks and lines.
    patch: Option<Rc<StagingPatch>>,
    hunk_markers: Option<HunkMarkers>,
    diff_path: SharedString,
    load_task: Task<()>,
    /// When the shown load started, for telemetry's diff load times.
    load_started: Option<std::time::Instant>,
    _subscriptions: Vec<Subscription>,
}

fn diff_mode(layout: DiffLayout) -> DiffMode {
    match layout {
        DiffLayout::Unified => DiffMode::Unified,
        DiffLayout::Split => DiffMode::Split,
    }
}

impl DiffView {
    pub fn new(
        repository: Entity<Repository>,
        github: Entity<GitHubRepository>,
        cx: &mut Context<Self>,
    ) -> Self {
        let (layout, highlight) = cx.try_global::<AppServices>().map_or(
            (DiffLayout::Split, DiffInlineHighlight::Words),
            |services| {
                (
                    services.settings.diff_layout,
                    services.settings.diff_inline_highlight,
                )
            },
        );
        let state = cx.new(|cx| {
            DiffState::new([], cx)
                .with_mode(diff_mode(layout))
                .with_inline_unit(inline_unit(highlight))
        });
        let subscriptions = vec![
            cx.observe(&repository, |this, _, cx| this.sync(cx)),
            cx.observe(&github, |this, _, cx| this.sync(cx)),
            cx.observe(&state, |_, _, cx| cx.notify()),
            cx.observe_global::<AppServices>(|this, cx| {
                let unit = inline_unit(AppServices::global(cx).settings.diff_inline_highlight);
                if this.state.read(cx).inline_unit() != unit {
                    this.state
                        .update(cx, |state, cx| state.set_inline_unit(unit, cx));
                }
                this.sync(cx);
            }),
        ];
        let mut view = Self {
            repository,
            github,
            state,
            focus_handle: cx.focus_handle().tab_stop(true),
            loaded_for: None,
            loaded_status: 0,
            loaded_ignore_whitespace: false,
            loaded_pull_files: 0,
            content: Content::Empty,
            generation: 0,
            patch: None,
            hunk_markers: None,
            diff_path: SharedString::default(),
            load_task: Task::ready(()),
            load_started: None,
            _subscriptions: subscriptions,
        };
        view.sync(cx);
        view
    }

    pub fn focus_handle(&self) -> &FocusHandle {
        &self.focus_handle
    }

    pub fn diff_state(&self) -> &Entity<DiffState> {
        &self.state
    }

    /// The pull request files `source` loads from, as a pointer to compare.
    fn pull_files_key(&self, source: Option<FileSource>, cx: &App) -> usize {
        let Some(FileSource::PullRequest(number)) = source else {
            return 0;
        };
        self.github
            .read(cx)
            .pull_detail(number)
            .and_then(|detail| detail.files.as_ref())
            .map_or(0, |files| Arc::as_ptr(files) as usize)
    }

    /// Conflicted files belong to the conflict editor, so they count as no file.
    fn sync(&mut self, cx: &mut Context<Self>) {
        let ignore_whitespace = cx
            .try_global::<AppServices>()
            .is_some_and(|services| services.settings.diff_ignore_whitespace);
        let repository = self.repository.read(cx);
        let open = repository
            .open_file()
            .filter(|open| open.source != FileSource::Conflict)
            .cloned();
        let status = Arc::as_ptr(repository.status()) as usize;
        let working_tree_source = matches!(
            open.as_ref().map(|open| open.source),
            Some(FileSource::Staged | FileSource::Unstaged)
        );
        let pull_files = self.pull_files_key(open.as_ref().map(|open| open.source), cx);
        let whitespace_changed = ignore_whitespace != self.loaded_ignore_whitespace;
        let stale = open != self.loaded_for
            || (working_tree_source && status != self.loaded_status)
            || pull_files != self.loaded_pull_files
            || whitespace_changed;
        if !stale {
            return;
        }
        self.loaded_status = status;
        self.loaded_pull_files = pull_files;
        self.loaded_ignore_whitespace = ignore_whitespace;
        if whitespace_changed {
            // The old patch stays on screen while the new one loads, but it
            // no longer matches what staging expects.
            self.patch = None;
            self.hunk_markers = None;
        }
        match open {
            Some(open) => self.load(open, cx),
            None => {
                self.loaded_for = None;
                self.generation += 1;
                self.load_task = Task::ready(());
                self.content = Content::Empty;
                self.state.update(cx, |state, cx| state.set_files([], cx));
                cx.notify();
            }
        }
    }

    fn load(&mut self, open: OpenFile, cx: &mut Context<Self>) {
        let refresh_same_file = self.loaded_for.as_ref() == Some(&open);
        self.loaded_for = Some(open.clone());
        self.generation += 1;
        let generation = self.generation;
        // Refreshing the same file after a status change isn't a new open.
        self.load_started = (!refresh_same_file).then(std::time::Instant::now);
        if !refresh_same_file {
            self.content = Content::Loading;
            self.state.update(cx, |state, cx| state.set_files([], cx));
        }
        if let FileSource::PullRequest(number) = open.source {
            // GitHub's patch is already in memory; it only needs parsing.
            match self.github.read(cx).pull_file_patch(number, &open.path) {
                PullPatch::Loading => {
                    self.load_task = Task::ready(());
                    self.content = Content::Loading;
                    self.state.update(cx, |state, cx| state.set_files([], cx));
                }
                PullPatch::Missing => {
                    self.load_task = Task::ready(());
                    self.content = Content::Error(
                        "GitHub shows no diff for this file (binary or too large).".into(),
                    )
                }
                PullPatch::Text(text) => {
                    let task = cx.background_spawn(async move {
                        Ok(prepare(FilePatch::Text(text.into_bytes())))
                    });
                    self.finish_load(generation, task, cx);
                }
            }
            cx.notify();
            return;
        }
        let workdir = self.repository.read(cx).workdir().to_path_buf();
        let scope = patch_scope(self.repository.read(cx), open.source, &open.path);
        let options = PatchOptions {
            force: open.force,
            ignore_whitespace: self.loaded_ignore_whitespace,
        };
        let task = cx.background_spawn(async move {
            let path = open.path.as_str();
            if ryft_git::is_lfs_path(&workdir, path) {
                return Ok(Prepared::Lfs);
            }
            let patch = match open.source {
                FileSource::Commit(oid) | FileSource::Stash(oid) => {
                    commit_file_patch(&workdir, oid, path, &scope, options)?
                }
                FileSource::Compare { base, target } => {
                    compare_file_patch(&workdir, base, target, path, &scope, options)?
                }
                FileSource::Staged => staged_file_patch(&workdir, path, &scope, options)?,
                FileSource::Unstaged | FileSource::Conflict | FileSource::PullRequest(_) => {
                    unstaged_file_patch(&workdir, path, &scope, options)?
                }
            };
            Ok(prepare(patch))
        });
        self.finish_load(generation, task, cx);
        cx.notify();
    }

    fn finish_load(
        &mut self,
        generation: u64,
        task: Task<Result<Prepared, GitError>>,
        cx: &mut Context<Self>,
    ) {
        self.load_task = cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                match result {
                    Ok(prepared) => this.install(prepared, cx),
                    Err(error) => this.content = Content::Error(error.to_string().into()),
                }
                cx.notify();
            })
            .log_err();
        });
    }

    /// The kind of patch the loaded file's hunks and lines apply as, if any.
    /// A patch without whitespace changes doesn't match the index, so its
    /// hunks can't be staged.
    fn patch_kind(&self, source: Option<FileSource>) -> Option<PatchKind> {
        match source {
            _ if self.loaded_ignore_whitespace => None,
            Some(FileSource::Unstaged) => Some(PatchKind::Stage),
            Some(FileSource::Staged) => Some(PatchKind::Unstage),
            _ => None,
        }
    }

    fn install(&mut self, prepared: Prepared, cx: &mut Context<Self>) {
        self.patch = None;
        self.hunk_markers = None;
        let (files, patch) = match prepared {
            Prepared::Lfs => {
                self.content = Content::Lfs;
                self.state.update(cx, |state, cx| state.set_files([], cx));
                return;
            }
            Prepared::TooLarge(bytes) => {
                self.content = Content::TooLarge(bytes);
                return;
            }
            Prepared::Image { kind, old, new } => {
                self.content = Content::Image {
                    old: ImagePane::new(kind, old),
                    new: ImagePane::new(kind, new),
                };
                self.state.update(cx, |state, cx| state.set_files([], cx));
                if self.load_started.take().is_some() {
                    crate::telemetry::view_opened(ryft_telemetry::event::View::ImageDiff, cx);
                }
                return;
            }
            Prepared::Empty => {
                self.content = Content::Empty;
                self.state.update(cx, |state, cx| state.set_files([], cx));
                return;
            }
            Prepared::Error(message) => {
                self.content = Content::Error(message.into());
                return;
            }
            Prepared::Text { files, patch } => (files, patch),
        };
        self.content = Content::Ready;
        if let Some(started) = self.load_started.take() {
            let language = files.first().map_or("text", |file| {
                gpui_kit::component::highlighter::Language::from_str(&file.language()).name()
            });
            ryft_telemetry::counters::count_diff_load(started.elapsed(), language);
        }
        self.diff_path = files
            .first()
            .map(|file| file.path().clone())
            .unwrap_or_default();
        let source = self.loaded_for.as_ref().map(|open| open.source);
        self.hunk_markers = self
            .patch_kind(source)
            .map(|kind| hunk_markers(&patch.parsed, &self.diff_path, kind));
        self.patch = Some(Rc::new(patch));
        self.state
            .update(cx, |state, cx| state.set_files(files, cx));
    }

    fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.repository
            .update(cx, |repository, cx| repository.set_open_file(None, cx));
        window.dispatch_action(Box::new(crate::graph_view::FocusGraph), cx);
    }

    fn sibling_paths(&self, cx: &App) -> Vec<String> {
        let repository = self.repository.read(cx);
        let Some(open) = repository.open_file() else {
            return Vec::new();
        };
        let entries = |entries: &[ryft_git::StatusEntry]| {
            entries.iter().map(|entry| entry.path.clone()).collect()
        };
        match open.source {
            FileSource::Commit(_) | FileSource::Stash(_) => repository
                .details()
                .details
                .as_ref()
                .map(|details| details.files.iter().map(|file| file.path.clone()).collect())
                .unwrap_or_default(),
            FileSource::Compare { .. } => repository
                .compare()
                .details
                .as_ref()
                .map(|details| details.files.iter().map(|file| file.path.clone()).collect())
                .unwrap_or_default(),
            FileSource::Staged => entries(&repository.status().staged),
            FileSource::Unstaged => entries(&repository.status().unstaged),
            FileSource::Conflict => entries(&repository.status().conflicted),
            FileSource::PullRequest(number) => self
                .github
                .read(cx)
                .pull_detail(number)
                .and_then(|detail| detail.files.as_ref())
                .map(|files| files.changed.iter().map(|file| file.path.clone()).collect())
                .unwrap_or_default(),
        }
    }

    fn step_file(&mut self, delta: isize, cx: &mut Context<Self>) {
        let paths = self.sibling_paths(cx);
        let Some(open) = self.repository.read(cx).open_file().cloned() else {
            return;
        };
        let Some(current) = paths.iter().position(|path| *path == open.path) else {
            return;
        };
        let Some(next) = current
            .checked_add_signed(delta)
            .and_then(|next| paths.get(next))
        else {
            return;
        };
        let next = OpenFile {
            source: open.source,
            path: next.clone(),
            force: false,
        };
        self.repository.update(cx, |repository, cx| {
            repository.set_open_file(Some(next), cx)
        });
    }

    fn set_layout(&mut self, layout: DiffLayout, cx: &mut Context<Self>) {
        self.state
            .update(cx, |state, cx| state.set_mode(diff_mode(layout), cx));
        AppServices::update_settings(cx, |settings| settings.diff_layout = layout);
    }

    fn stage_toggle(&mut self, cx: &mut Context<Self>) {
        let Some(open) = self.repository.read(cx).open_file().cloned() else {
            return;
        };
        let (operation, source) = match open.source {
            FileSource::Unstaged => (
                Operation::Stage(vec![open.path.clone()]),
                FileSource::Staged,
            ),
            FileSource::Staged => (
                Operation::Unstage(vec![open.path.clone()]),
                FileSource::Unstaged,
            ),
            _ => return,
        };
        self.repository.update(cx, |repository, cx| {
            repository.run(operation, cx);
            repository.set_open_file(
                Some(OpenFile {
                    source,
                    path: open.path,
                    force: false,
                }),
                cx,
            );
        });
    }

    fn show_anyway(&mut self, cx: &mut Context<Self>) {
        if let Some(mut open) = self.repository.read(cx).open_file().cloned() {
            open.force = true;
            self.repository.update(cx, |repository, cx| {
                repository.set_open_file(Some(open), cx)
            });
        }
    }

    /// Stages, unstages or discards one hunk, or the selected lines when
    /// `hunk` is `None`.
    fn apply_patch(&mut self, kind: PatchKind, hunk: Option<usize>, cx: &mut Context<Self>) {
        if self.loaded_ignore_whitespace {
            return;
        }
        let Some(patch) = self.patch.clone() else {
            return;
        };
        let reverse = kind != PatchKind::Stage;
        let text = match hunk {
            Some(hunk) => partial_patch(&patch.parsed, reverse, |index, _| index == hunk),
            None => {
                let Some(range) = self.state.read(cx).selected_lines() else {
                    return;
                };
                patch.selected_lines_patch(&range, reverse)
            }
        };
        let Some(text) = text else {
            self.repository.update(cx, |_, cx| {
                cx.emit(RepositoryEvent::Warning(
                    "Select changed lines first. Part of a new or deleted file can't be unstaged or discarded."
                        .into(),
                ))
            });
            return;
        };
        let Some(path) = self
            .repository
            .read(cx)
            .open_file()
            .map(|open_file| open_file.path.clone())
        else {
            return;
        };
        let operation = Operation::ApplyPatch {
            patch: text,
            kind,
            path,
        };
        self.repository
            .update(cx, |repository, cx| repository.run(operation, cx));
    }

    fn confirm_discard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let view = cx.entity().downgrade();
        crate::dialogs::confirm(
            crate::dialogs::Confirmation::new("Discard the selected lines?", "Discard")
                .description(
                    "The selected changes are removed from the working tree. Repository → Undo brings them back.",
                )
                .danger(),
            move |_, cx| {
                view.update(cx, |view, cx| {
                    view.apply_patch(PatchKind::Discard, None, cx)
                })
                .log_err();
            },
            window,
            cx,
        );
    }

    /// Shows the drafted review comments of pull request `number` under
    /// their lines and lets the user add more.
    fn with_review_comments(&self, diff: Diff, number: u64, cx: &App) -> Diff {
        let path = self.diff_path.clone();
        let drafts: Vec<(ElementId, usize, SharedString, DiffLinePosition)> = self
            .github
            .read(cx)
            .review_drafts(number)
            .iter()
            .enumerate()
            .filter(|(_, draft)| draft.path == path.as_ref())
            .map(|(index, draft)| {
                let side = match draft.side {
                    ReviewSide::Left => DiffSide::Original,
                    ReviewSide::Right => DiffSide::Modified,
                };
                (
                    keyed_id("review-draft", index.to_string()),
                    index,
                    SharedString::from(draft.body.clone()),
                    DiffLinePosition::new(path.clone(), side, draft.line as usize),
                )
            })
            .collect();
        let annotations: Vec<DiffAnnotation> = drafts
            .iter()
            .map(|(id, _, _, position)| DiffAnnotation::line(id.clone(), position.clone()))
            .collect();
        let drafts = Rc::new(drafts);
        let github = self.github.clone();
        let add_github = self.github.clone();
        diff.annotations(annotations)
            .render_annotation(move |annotation, _, cx| {
                let Some((_, index, body, _)) = drafts
                    .iter()
                    .find(|(id, _, _, _)| id == annotation.id())
                    .cloned()
                else {
                    return div().into_any_element();
                };
                let github = github.clone();
                h_flex()
                    .w_full()
                    .items_start()
                    .gap_2()
                    .p_2()
                    .rounded(cx.theme().radius)
                    .border_1()
                    .border_color(cx.theme().border)
                    .bg(cx.theme().muted)
                    .text_sm()
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child("Pending comment"),
                            )
                            .children(
                                body.lines()
                                    .map(|line| div().child(SharedString::from(line.to_string())))
                                    .collect::<Vec<_>>(),
                            ),
                    )
                    .child(
                        Button::new(keyed_id("review-draft-remove", index.to_string()))
                            .ghost()
                            .xsmall()
                            .label("Remove")
                            .on_click(move |_, _, cx| {
                                github.update(cx, |github, cx| {
                                    github.remove_review_comment(number, index, cx)
                                })
                            }),
                    )
                    .into_any_element()
            })
            .on_add_annotation(move |range, window, cx| {
                crate::github_view::open_review_comment_dialog(
                    add_github.clone(),
                    number,
                    range.clone(),
                    window,
                    cx,
                )
            })
    }

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let repository = self.repository.read(cx);
        let open = repository.open_file().cloned();
        let path: SharedString = open
            .as_ref()
            .map(|open| open.path.clone())
            .unwrap_or_default()
            .into();
        let paths = self.sibling_paths(cx);
        let position = open
            .as_ref()
            .and_then(|open| paths.iter().position(|path| *path == open.path));
        let mode = self.state.read(cx).mode();
        let source = open.as_ref().map(|open| open.source);
        let has_selection = self.patch.is_some() && self.state.read(cx).selected_lines().is_some();
        let ignore_whitespace = self.loaded_ignore_whitespace;
        let lines_disabled = ignore_whitespace || !has_selection;
        let lines_tooltip = |tooltip: &'static str| {
            if ignore_whitespace {
                LINES_NEED_WHITESPACE
            } else {
                tooltip
            }
        };
        let showing_image = matches!(self.content, Content::Image { .. });
        let pull_request = matches!(source, Some(FileSource::PullRequest(_)));
        h_flex()
            .flex_none()
            .h_10()
            .px_2()
            .gap_2()
            .border_b_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().list_head)
            .child(
                Button::new("diff-back")
                    .ghost()
                    .small()
                    .icon(IconName::ArrowLeft)
                    .tooltip_with_action("Back to graph", &CloseDiff, Some("DiffView"))
                    .on_click(cx.listener(|this, _, window, cx| this.close(window, cx))),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_sm()
                    .font_family(cx.theme().mono_font_family.clone())
                    .child(path.clone()),
            )
            .when(!pull_request, |this| {
                let history_path = path.clone();
                let blame_path = path.clone();
                this.child(
                    Button::new("diff-file-history")
                        .ghost()
                        .small()
                        .label("History")
                        .tooltip("Commits that changed this file")
                        .on_click(move |_, window, cx| {
                            window.dispatch_action(
                                Box::new(crate::InspectFile {
                                    path: history_path.clone(),
                                    blame: false,
                                }),
                                cx,
                            )
                        }),
                )
                .child(
                    Button::new("diff-file-blame")
                        .ghost()
                        .small()
                        .label("Blame")
                        .tooltip("Who last changed each line")
                        .on_click(move |_, window, cx| {
                            window.dispatch_action(
                                Box::new(crate::InspectFile {
                                    path: blame_path.clone(),
                                    blame: true,
                                }),
                                cx,
                            )
                        }),
                )
            })
            .child(
                h_flex()
                    .gap_1()
                    .child(
                        Button::new("diff-previous-change")
                            .ghost()
                            .small()
                            .icon(IconName::ArrowUp)
                            .tooltip_with_action(
                                "Previous change",
                                &PreviousChange,
                                Some("DiffView"),
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.update(cx, |state, cx| state.previous_change(cx))
                            })),
                    )
                    .child(
                        Button::new("diff-next-change")
                            .ghost()
                            .small()
                            .icon(IconName::ArrowDown)
                            .tooltip_with_action("Next change", &NextChange, Some("DiffView"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.update(cx, |state, cx| state.next_change(cx))
                            })),
                    )
                    .child(
                        Button::new("diff-previous-file")
                            .ghost()
                            .small()
                            .icon(IconName::ChevronLeft)
                            .tooltip_with_action("Previous file", &PreviousFile, Some("DiffView"))
                            .disabled(position.is_none_or(|position| position == 0))
                            .on_click(cx.listener(|this, _, _, cx| this.step_file(-1, cx))),
                    )
                    .child(
                        Button::new("diff-next-file")
                            .ghost()
                            .small()
                            .icon(IconName::ChevronRight)
                            .tooltip_with_action("Next file", &NextFile, Some("DiffView"))
                            .disabled(position.is_none_or(|position| position + 1 >= paths.len()))
                            .on_click(cx.listener(|this, _, _, cx| this.step_file(1, cx))),
                    ),
            )
            .child(
                ButtonGroup::new("diff-layout")
                    .small()
                    .outline()
                    .child(
                        Button::new("diff-unified")
                            .label("Unified")
                            .selected(mode == DiffMode::Unified),
                    )
                    .child(
                        Button::new("diff-split")
                            .label("Split")
                            .selected(mode == DiffMode::Split),
                    )
                    .on_click(cx.listener(|this, selected: &Vec<usize>, _, cx| {
                        let layout = if selected.first() == Some(&0) {
                            DiffLayout::Unified
                        } else {
                            DiffLayout::Split
                        };
                        this.set_layout(layout, cx);
                    })),
            )
            .when(!showing_image && !pull_request, |this| {
                this.child(
                    Button::new("diff-ignore-whitespace")
                        .small()
                        .ghost()
                        .label("Ignore Whitespace")
                        .selected(ignore_whitespace)
                        .tooltip("Hide changes that only add or remove spaces")
                        .on_click(|_, _, cx| {
                            AppServices::update_settings(cx, |settings| {
                                settings.diff_ignore_whitespace = !settings.diff_ignore_whitespace
                            })
                        }),
                )
            })
            .when_some(
                source.and_then(crate::external_tools::tool_source),
                |this, tool_source| {
                    let path = path.to_string();
                    this.child(
                        Button::new("diff-open-tool")
                            .small()
                            .ghost()
                            .label("Diff Tool")
                            .tooltip("Open this file in the diff tool from your Git configuration")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                let repository = this.repository.clone();
                                crate::external_tools::open_diff_tool(
                                    &repository,
                                    tool_source,
                                    path.clone(),
                                    window,
                                    cx,
                                );
                            })),
                    )
                },
            )
            .when(source == Some(FileSource::Unstaged), |this| {
                this.child(
                    Button::new("diff-discard-lines")
                        .small()
                        .ghost()
                        .label("Discard Lines…")
                        .disabled(lines_disabled)
                        .tooltip(lines_tooltip(
                            "Discard the selected lines from the working tree",
                        ))
                        .on_click(
                            cx.listener(|this, _, window, cx| this.confirm_discard(window, cx)),
                        ),
                )
                .child(
                    Button::new("diff-stage-lines")
                        .small()
                        .outline()
                        .label("Stage Lines")
                        .disabled(lines_disabled)
                        .tooltip(lines_tooltip("Stage the selected lines"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.apply_patch(PatchKind::Stage, None, cx)
                        })),
                )
                .child(
                    Button::new("diff-stage-file")
                        .small()
                        .primary()
                        .label("Stage File")
                        .on_click(cx.listener(|this, _, _, cx| this.stage_toggle(cx))),
                )
            })
            .when(source == Some(FileSource::Staged), |this| {
                this.child(
                    Button::new("diff-unstage-lines")
                        .small()
                        .outline()
                        .label("Unstage Lines")
                        .disabled(lines_disabled)
                        .tooltip(lines_tooltip("Unstage the selected lines"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.apply_patch(PatchKind::Unstage, None, cx)
                        })),
                )
                .child(
                    Button::new("diff-unstage-file")
                        .small()
                        .outline()
                        .label("Unstage File")
                        .on_click(cx.listener(|this, _, _, cx| this.stage_toggle(cx))),
                )
            })
    }

    fn render_body(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let centered = || v_flex().size_full().items_center().justify_center().gap_3();
        match &self.content {
            Content::Loading => centered().child(Spinner::new()).into_any_element(),
            Content::Empty => crate::ui::empty_state(
                gpui_kit::assets::IconName::Check,
                "No changes",
                "This file has no differences.",
            )
            .into_any_element(),
            Content::TooLarge(bytes) => centered()
                .child(format!("This diff is {}.", format_size(*bytes)))
                .child(
                    Button::new("diff-show-anyway")
                        .outline()
                        .label("Show anyway")
                        .on_click(cx.listener(|this, _, _, cx| this.show_anyway(cx))),
                )
                .into_any_element(),
            Content::Lfs => {
                let repository = self.repository.read(cx);
                let open = repository.open_file();
                let path = open.map(|open| open.path.clone()).unwrap_or_default();
                let working_copy = open
                    .filter(|open| matches!(open.source, FileSource::Staged | FileSource::Unstaged))
                    .map(|open| repository.workdir().join(&open.path));
                centered()
                    .child(format!("{path} is stored in Git LFS."))
                    .child(
                        div()
                            .text_sm()
                            .text_color(cx.theme().muted_foreground)
                            .child("Ryft doesn't show changes to LFS files."),
                    )
                    .when_some(working_copy, |this, full_path| {
                        this.child(
                            Button::new("diff-open-file")
                                .outline()
                                .label("Open file")
                                .on_click(move |_, _, cx| cx.open_with_system(&full_path)),
                        )
                    })
                    .into_any_element()
            }
            Content::Error(message) => {
                let path = self
                    .repository
                    .read(cx)
                    .open_file()
                    .map(|open| self.repository.read(cx).workdir().join(&open.path));
                centered()
                    .child(div().font_semibold().child("Couldn't show this diff"))
                    .child(
                        div()
                            .text_sm()
                            .text_color(cx.theme().muted_foreground)
                            .child(message.clone()),
                    )
                    .when_some(path, |this, path| {
                        this.child(
                            Button::new("diff-open-file")
                                .outline()
                                .label("Open file")
                                .on_click(move |_, _, cx| cx.open_with_system(&path)),
                        )
                    })
                    .into_any_element()
            }
            Content::Image { old, new } => {
                let muted = cx.theme().muted_foreground;
                let pane = |id: &'static str, label: &'static str, pane: Option<&ImagePane>| {
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .gap_2()
                        .child(
                            h_flex()
                                .gap_2()
                                .text_sm()
                                .child(div().font_semibold().child(label))
                                .when_some(pane, |this, pane| {
                                    this.child(
                                        div().text_color(muted).child(format_size(pane.bytes)),
                                    )
                                }),
                        )
                        .child(match pane {
                            Some(pane) => div()
                                .id(id)
                                .flex_1()
                                .min_h_0()
                                .child(
                                    img(pane.image.clone())
                                        .max_w_full()
                                        .max_h_full()
                                        .object_fit(ObjectFit::Contain),
                                )
                                .into_any_element(),
                            None => div()
                                .text_sm()
                                .text_color(muted)
                                .child("No image")
                                .into_any_element(),
                        })
                };
                h_flex()
                    .size_full()
                    .items_start()
                    .gap_4()
                    .child(pane("diff-image-old", "Before", old.as_ref()))
                    .child(pane("diff-image-new", "After", new.as_ref()))
                    .into_any_element()
            }
            Content::Ready => {
                let wrap = cx
                    .try_global::<AppServices>()
                    .is_some_and(|services| services.settings.diff_wrap);
                let source = self.repository.read(cx).open_file().map(|open| open.source);
                let diff = Diff::new(&self.state).line_number(true).soft_wrap(wrap);
                let markers = self
                    .hunk_markers
                    .as_ref()
                    .filter(|markers| Some(markers.kind) == self.patch_kind(source));
                let diff = match markers {
                    Some(HunkMarkers {
                        kind,
                        markers,
                        hunks,
                    }) => {
                        let kind = *kind;
                        let hunks = hunks.clone();
                        let view = cx.entity().downgrade();
                        let (icon, tooltip) = match kind {
                            PatchKind::Stage => (IconName::Plus, "Stage hunk"),
                            _ => (IconName::Minus, "Unstage hunk"),
                        };
                        diff.gutter_markers(markers.iter().cloned())
                            .render_gutter_marker(move |marker, _, _| {
                                let hunk = hunks.get(marker.id()).copied();
                                let view = view.clone();
                                Button::new(marker.id().clone())
                                    .ghost()
                                    .xsmall()
                                    .icon(icon.clone())
                                    .tooltip(tooltip)
                                    .on_click(move |_, _, cx| {
                                        if let Some(hunk) = hunk {
                                            view.update(cx, |view, cx| {
                                                view.apply_patch(kind, Some(hunk), cx)
                                            })
                                            .log_err();
                                        }
                                    })
                            })
                    }
                    None => diff,
                };
                let diff = match source {
                    Some(FileSource::PullRequest(number)) => {
                        self.with_review_comments(diff, number, cx)
                    }
                    _ => diff,
                };
                div().size_full().child(diff).into_any_element()
            }
        }
    }
}

impl Render for DiffView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .id("diff-view")
            .key_context("DiffView")
            .track_focus(&self.focus_handle)
            .size_full()
            .min_w_0()
            .bg(cx.theme().background)
            .on_action(cx.listener(|this, _: &CloseDiff, window, cx| this.close(window, cx)))
            .on_action(cx.listener(|this, _: &NextFile, _, cx| this.step_file(1, cx)))
            .on_action(cx.listener(|this, _: &PreviousFile, _, cx| this.step_file(-1, cx)))
            .on_action(cx.listener(|this, _: &NextChange, _, cx| {
                this.state.update(cx, |state, cx| state.next_change(cx))
            }))
            .on_action(cx.listener(|this, _: &PreviousChange, _, cx| {
                this.state.update(cx, |state, cx| state.previous_change(cx))
            }))
            .child(self.render_header(cx))
            .child(div().flex_1().min_h_0().p_2().child(self.render_body(cx)))
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use gpui_kit::component::diff::{DiffFile, DiffFileStatus, DiffLineRange, DiffSide};
    use ryft_git::{
        FilePatch, PatchOptions, PatchScope, commit_file_patch, load_commit_details, load_status,
        parse_patch, staged_file_patch, test_support::TestRepo, unstaged_file_patch,
    };

    use super::{Prepared, StagingPatch, listed_scope, prepare};

    const DEFAULT: PatchOptions = PatchOptions {
        force: false,
        ignore_whitespace: false,
    };

    fn parse_one(patch: FilePatch) -> DiffFile {
        let FilePatch::Text(bytes) = patch else {
            panic!("patch unexpectedly too large");
        };
        let text = String::from_utf8_lossy(&bytes);
        let mut files = DiffFile::parse(&text).unwrap_or_else(|error| {
            panic!("DiffFile::parse rejected:\n{text}\n{error}");
        });
        assert_eq!(files.len(), 1, "{text}");
        files.remove(0)
    }

    #[test]
    fn git2_patches_are_accepted_by_the_diff_parser() {
        let repo = TestRepo::new().unwrap();
        let body = (0..30).map(|ix| format!("line {ix}\n")).collect::<String>();
        repo.write("modified.txt", "one\ntwo\n").unwrap();
        repo.write("deleted.txt", "bye\n").unwrap();
        repo.write("renamed_old.txt", &body).unwrap();
        repo.write("crlf.txt", "one\r\ntwo\r\n").unwrap();
        repo.write("no-newline.txt", "one\ntwo").unwrap();
        std::fs::write(repo.workdir().join("binary.bin"), [0u8, 1, 2, 3, 255, 0]).unwrap();
        let base = repo.commit_all("Base").unwrap();

        repo.write("modified.txt", "one\nTWO\n").unwrap();
        std::fs::remove_file(repo.workdir().join("deleted.txt")).unwrap();
        repo.write("new.txt", "fresh\n").unwrap();
        repo.write("crlf.txt", "one\r\nTWO\r\n").unwrap();
        repo.write("no-newline.txt", "one\nTWO").unwrap();
        std::fs::write(repo.workdir().join("binary.bin"), [0u8, 9, 9, 9, 255, 0]).unwrap();
        repo.git(&["mv", "renamed_old.txt", "renamed_new.txt"])
            .unwrap();

        let workdir = repo.workdir();
        let cases = [
            ("new.txt", DiffFileStatus::Added),
            ("modified.txt", DiffFileStatus::Modified),
            ("deleted.txt", DiffFileStatus::Deleted),
            ("crlf.txt", DiffFileStatus::Modified),
            ("no-newline.txt", DiffFileStatus::Modified),
        ];
        for (path, status) in cases {
            let file =
                parse_one(unstaged_file_patch(workdir, path, &PatchScope::File, DEFAULT).unwrap());
            assert_eq!(file.status(), status, "{path}");
        }
        let binary = parse_one(
            unstaged_file_patch(workdir, "binary.bin", &PatchScope::File, DEFAULT).unwrap(),
        );
        assert!(binary.is_binary());

        let renamed_scope = PatchScope::RenamedFrom("renamed_old.txt".into());
        let renamed = parse_one(
            staged_file_patch(workdir, "renamed_new.txt", &renamed_scope, DEFAULT).unwrap(),
        );
        assert_eq!(renamed.status(), DiffFileStatus::Renamed);

        repo.git(&["add", "-A"]).unwrap();
        let commit = repo.commit_all("Change everything").unwrap();
        let commit_cases = [
            ("new.txt", DiffFileStatus::Added),
            ("modified.txt", DiffFileStatus::Modified),
            ("deleted.txt", DiffFileStatus::Deleted),
            ("renamed_new.txt", DiffFileStatus::Renamed),
            ("crlf.txt", DiffFileStatus::Modified),
            ("no-newline.txt", DiffFileStatus::Modified),
        ];
        for (path, status) in commit_cases {
            let scope = match status {
                DiffFileStatus::Renamed => renamed_scope.clone(),
                _ => PatchScope::File,
            };
            let file =
                parse_one(commit_file_patch(workdir, commit, path, &scope, DEFAULT).unwrap());
            assert_eq!(file.status(), status, "{path}");
        }
        let binary = parse_one(
            commit_file_patch(workdir, commit, "binary.bin", &PatchScope::File, DEFAULT).unwrap(),
        );
        assert!(binary.is_binary());
        let root = parse_one(
            commit_file_patch(workdir, base, "modified.txt", &PatchScope::File, DEFAULT).unwrap(),
        );
        assert_eq!(root.status(), DiffFileStatus::Added);
    }

    /// A patch of `lines` changed lines in one hunk, each line replaced.
    fn rewritten_patch(lines: usize) -> Vec<u8> {
        let mut patch = format!(
            "diff --git a/f.txt b/f.txt\nindex 1..2 100644\n--- a/f.txt\n+++ b/f.txt\n@@ -1,{lines} +1,{lines} @@\n"
        );
        for ix in 0..lines {
            patch.push_str(&format!("-old {ix}\n"));
        }
        for ix in 0..lines {
            patch.push_str(&format!("+new {ix}\n"));
        }
        patch.into_bytes()
    }

    const PATCH: &[u8] = b"diff --git a/f.txt b/f.txt\nindex 1..2 100644\n--- a/f.txt\n+++ b/f.txt\n@@ -1,4 +1,4 @@\n one\n-two\n+TWO\n three\n four\n@@ -8,3 +8,4 @@\n eight\n nine\n+nine and a half\n ten\n";

    #[test]
    fn selected_lines_map_to_their_patch_lines() {
        let patch = StagingPatch::new(parse_patch(PATCH));
        let selected = |range: DiffLineRange, reverse| {
            String::from_utf8(patch.selected_lines_patch(&range, reverse).unwrap()).unwrap()
        };

        let deletion = selected(DiffLineRange::new("f.txt", DiffSide::Original, 2, 2), false);
        assert!(deletion.contains(" one\n-two\n three\n"), "{deletion}");
        assert!(!deletion.contains("@@ -8"), "{deletion}");

        // From the added line of the first hunk to the one of the second;
        // the deletion before the span stays as context.
        let additions = selected(
            DiffLineRange::new("f.txt", DiffSide::Modified, 2, 10),
            false,
        );
        assert!(
            additions.contains(" one\n two\n+TWO\n three\n"),
            "{additions}"
        );
        assert!(
            additions.contains(" nine\n+nine and a half\n ten\n"),
            "{additions}"
        );

        // A selection dragged upwards across both sides covers every line.
        let everything = selected(
            DiffLineRange::new("f.txt", DiffSide::Modified, 10, 2)
                .with_end_side(DiffSide::Original),
            true,
        );
        assert!(everything.contains("-two\n+TWO\n"), "{everything}");
        assert!(everything.contains("+nine and a half\n"), "{everything}");

        let outside = DiffLineRange::new("f.txt", DiffSide::Modified, 40, 41);
        assert!(patch.selected_lines_patch(&outside, false).is_none());
    }

    fn median(mut samples: Vec<Duration>) -> Duration {
        samples.sort();
        samples[samples.len() / 2]
    }

    /// The time from requesting a file's diff to data ready to install, the
    /// median of three runs.
    fn time_load(load: impl Fn() -> FilePatch) -> Duration {
        median(
            (0..3)
                .map(|_| {
                    let start = Instant::now();
                    let prepared = prepare(load());
                    assert!(matches!(prepared, Prepared::Text { .. }));
                    start.elapsed()
                })
                .collect(),
        )
    }

    #[test]
    #[ignore = "generates a repository with 20,000 changed files; run with --release -- --ignored"]
    fn diff_load_performance() {
        let files: usize = std::env::var("RYFT_DIFF_BENCH_FILES")
            .ok()
            .and_then(|files| files.parse().ok())
            .unwrap_or(20_000);
        let repo = TestRepo::new().unwrap();
        let workdir = repo.workdir();
        let file_path = |ix: usize| format!("src/d{}/f{ix}.txt", ix % 100);
        let write = |path: &str, text: &str| {
            let path = workdir.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        let lines = |prefix: &str, count: usize| {
            (0..count)
                .map(|ix| format!("{prefix} line {ix}\n"))
                .collect::<String>()
        };
        for ix in 0..files {
            write(&file_path(ix), &lines(&format!("file {ix}"), 10));
        }
        write("renamed_old.txt", &lines("moved", 200));
        write("large.txt", &lines("old", 50_000));
        repo.commit_all("Base").unwrap();
        for ix in 0..files {
            write(&file_path(ix), &lines(&format!("changed {ix}"), 10));
        }
        repo.git(&["mv", "renamed_old.txt", "renamed_new.txt"])
            .unwrap();
        write("large.txt", &lines("new", 50_000));

        println!("{files} changed files; click-to-diff latency (patch + both parses):");
        let modified = file_path(files / 2);
        let status = load_status(workdir).unwrap();
        let entry = status
            .unstaged
            .iter()
            .find(|entry| entry.path == modified)
            .unwrap();
        let scope = listed_scope(entry.kind, entry.old_path.clone());
        assert_eq!(scope, PatchScope::File);
        let unstaged = |scope: &PatchScope| {
            time_load(|| unstaged_file_patch(workdir, &modified, scope, DEFAULT).unwrap())
        };
        println!(
            "  working tree, modified file: whole tree {:?}, scoped {:?}",
            unstaged(&PatchScope::Tree),
            unstaged(&scope)
        );

        repo.git(&["add", "-A"]).unwrap();
        let commit = repo.commit_all("Change everything").unwrap();
        let details = load_commit_details(workdir, commit).unwrap();
        for (label, path) in [
            ("modified file", modified.as_str()),
            ("renamed file", "renamed_new.txt"),
            ("50,000 changed lines", "large.txt"),
        ] {
            let file = details.files.iter().find(|file| file.path == path).unwrap();
            let scope = listed_scope(file.kind, file.old_path.clone());
            let load = |scope: &PatchScope| {
                let options = PatchOptions {
                    force: true,
                    ignore_whitespace: false,
                };
                time_load(|| commit_file_patch(workdir, commit, path, scope, options).unwrap())
            };
            println!(
                "  commit, {label}: whole tree {:?}, scoped {:?}",
                load(&PatchScope::Tree),
                load(&scope)
            );
        }

        println!("Preparing a selection of every line of one hunk:");
        for changed in [5_000, 10_000, 20_000, 40_000] {
            let patch = StagingPatch::new(parse_patch(&rewritten_patch(changed)));
            let range = DiffLineRange::new("f.txt", DiffSide::Original, 1, changed)
                .with_end_side(DiffSide::Modified);
            let elapsed = median(
                (0..3)
                    .map(|_| {
                        let start = Instant::now();
                        assert!(patch.selected_lines_patch(&range, false).is_some());
                        start.elapsed()
                    })
                    .collect(),
            );
            println!("  {changed} changed lines: {elapsed:?}");
        }
    }

    #[gpui_kit::test]
    async fn hunk_marker_stages_only_that_hunk(cx: &mut gpui_kit::TestAppContext) {
        use std::time::Duration;

        use gpui_kit::{
            AppContext as _,
            test::{TestAppContextExt as _, TestWindowExt as _},
        };

        use crate::{
            keyed_id,
            repository::{FileSource, OpenFile},
            workspace::tests::{init_test_app, open_workspace},
        };

        cx.executor().allow_parking();
        let config_dir = tempfile::tempdir().unwrap();
        cx.update(|cx| init_test_app(config_dir.path(), cx));
        let repo = TestRepo::new().unwrap();
        let original: String = (1..=20).map(|ix| format!("line {ix}\n")).collect();
        repo.write("f.txt", &original).unwrap();
        repo.commit_all("Twenty lines").unwrap();
        repo.write(
            "f.txt",
            &original
                .replace("line 2\n", "line two\n")
                .replace("line 19\n", "line nineteen\n"),
        )
        .unwrap();

        let (handle, workspace) = open_workspace(&repo, cx);
        let timeout = Duration::from_secs(30);
        cx.wait_for(handle, timeout, |window, _| {
            window.try_find(keyed_id("stage-file", "f.txt")).is_some()
        })
        .await;
        let repository = cx.update(|cx| workspace.read(cx).repository().cloned().unwrap());
        cx.update(|cx| {
            repository.update(cx, |repository, cx| {
                repository.set_open_file(
                    Some(OpenFile {
                        source: FileSource::Unstaged,
                        path: "f.txt".into(),
                        force: false,
                    }),
                    cx,
                )
            })
        });
        cx.wait_for(handle, timeout, |window, _| {
            window.try_find(keyed_id("hunk-marker", "1")).is_some()
        })
        .await;
        cx.update_window(handle, |_, window, cx| {
            window.click(keyed_id("hunk-marker", "1"), cx)
        })
        .unwrap();
        cx.wait_for(handle, timeout, |_, _| {
            repo.git(&["diff", "--cached", "--name-only"])
                .unwrap()
                .contains("f.txt")
        })
        .await;
        let staged = repo.git(&["diff", "--cached"]).unwrap();
        assert!(staged.contains("+line nineteen"), "{staged}");
        assert!(!staged.contains("line two"), "{staged}");
        let unstaged = repo.git(&["diff"]).unwrap();
        assert!(unstaged.contains("+line two"), "{unstaged}");
    }

    #[gpui_kit::test]
    async fn ignoring_whitespace_hides_hunk_markers(cx: &mut gpui_kit::TestAppContext) {
        use std::time::Duration;

        use gpui_kit::{
            AppContext as _,
            test::{TestAppContextExt as _, TestWindowExt as _},
        };

        use crate::{
            keyed_id,
            repository::{FileSource, OpenFile},
            workspace::{
                AppServices,
                tests::{init_test_app, open_workspace},
            },
        };

        cx.executor().allow_parking();
        let config_dir = tempfile::tempdir().unwrap();
        cx.update(|cx| {
            init_test_app(config_dir.path(), cx);
            AppServices::update_settings(cx, |settings| settings.diff_ignore_whitespace = true);
        });
        let repo = TestRepo::new().unwrap();
        let original: String = (1..=20).map(|ix| format!("line {ix}\n")).collect();
        repo.write("f.txt", &original).unwrap();
        repo.commit_all("Twenty lines").unwrap();
        repo.write(
            "f.txt",
            &original
                .replace("line 2\n", "line  2\n")
                .replace("line 19\n", "line nineteen\n"),
        )
        .unwrap();

        let (handle, workspace) = open_workspace(&repo, cx);
        let timeout = Duration::from_secs(30);
        cx.wait_for(handle, timeout, |window, _| {
            window.try_find(keyed_id("stage-file", "f.txt")).is_some()
        })
        .await;
        let repository = cx.update(|cx| workspace.read(cx).repository().cloned().unwrap());
        cx.update(|cx| {
            repository.update(cx, |repository, cx| {
                repository.set_open_file(
                    Some(OpenFile {
                        source: FileSource::Unstaged,
                        path: "f.txt".into(),
                        force: false,
                    }),
                    cx,
                )
            })
        });
        cx.wait_for(handle, timeout, |window, _| {
            !window.find_all(("line", 0usize)).is_empty()
        })
        .await;
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find(keyed_id("hunk-marker", "0")).is_none());
        })
        .unwrap();
    }
}
