use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, atomic::AtomicBool},
    time::{Duration, Instant},
};

use gpui_kit::{AppContext as _, Context, EventEmitter, SharedString, Subscription, Task};
use notify::Watcher as _;
use ryft_git::{
    CommandErrorKind, CommitDetails, CommitSummary, CompareDetails, CompareMode, GitError,
    IgnoreChecker, MergeMode, Oid, Operation, OperationOutcome, PendingUndo, Progress,
    RepoLocation, RepoSnapshot, RunOptions, SequenceState, SwitchTarget, Topology, UndoEntry,
    WorkingTreeStatus, load_commit_details, load_commit_summaries, load_compare, load_snapshot,
    load_status, load_topology,
};
use ryft_graph::{GraphBuilder, GraphRow};
use ryft_telemetry::{
    Event,
    event::{
        Bucket, Hosting, Outcome as TelemetryOutcome, RepositoryOpened, RepositorySource, View,
    },
};

use ryft_config::Profile;

use crate::{
    ResultExt as _,
    git_helpers::{PendingPassphrase, PendingToken},
    github::{self, GitHubTokens},
    profile,
    signing::{self, SignatureState},
    telemetry,
    workspace::{AppServices, failure_message, save_pending_passphrases, save_pending_tokens},
};

const WATCH_DEBOUNCE: Duration = Duration::from_millis(300);

/// Rows laid out per step as the list scrolls toward the end of the layout.
/// Lane layout reads no commits, so it runs far ahead of the summaries.
const LAYOUT_BATCH: usize = 2000;
pub const WIP_ID: u32 = u32::MAX;
/// Rows above and below the visible range that are laid out and whose
/// summaries are read before they scroll into view.
const PREFETCH_ROWS: usize = 500;
/// Commit summaries are read and dropped in chunks of this many rows.
const SUMMARY_CHUNK: usize = 256;
/// Once more summaries than this are held, those of rows further than this
/// from the visible range are dropped, which bounds the memory a long scroll
/// or a deep jump leaves behind.
const RETAINED_ROWS: usize = 4096;
const MAX_UNDO_ENTRIES: usize = 50;

/// Removes the undo pins an earlier session left, once: when the repository
/// is first read, or before its first operation pins anything if that comes
/// first.
type StaleUndoPins = Arc<LazyLock<(), Box<dyn FnOnce() + Send>>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Selection {
    Wip,
    Commit(Oid),
    Stash {
        index: usize,
        oid: Oid,
    },
    /// The changes from `base` to `target`, or with
    /// [`CompareMode::MergeBase`] from their merge base to `target`. `base`
    /// and `target` are the commits the user chose either way.
    Compare {
        base: Oid,
        target: Oid,
        mode: CompareMode,
    },
    PullRequest(u64),
    WorkflowRun(u64),
    Issue(u64),
}

impl Selection {
    pub fn oid(&self) -> Option<Oid> {
        match self {
            Selection::Wip
            | Selection::Compare { .. }
            | Selection::PullRequest(_)
            | Selection::WorkflowRun(_)
            | Selection::Issue(_) => None,
            Selection::Commit(oid) | Selection::Stash { oid, .. } => Some(*oid),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RefreshScope {
    pub refs: bool,
    pub status: bool,
}

impl RefreshScope {
    pub const ALL: RefreshScope = RefreshScope {
        refs: true,
        status: true,
    };

    pub fn union(self, other: RefreshScope) -> RefreshScope {
        RefreshScope {
            refs: self.refs || other.refs,
            status: self.status || other.status,
        }
    }
}

#[derive(Default)]
pub struct HistoryState {
    pub topology: Option<Arc<Topology>>,
    /// The lane layout of the rows laid out so far, the WIP row first when
    /// there is one.
    pub rows: Vec<GraphRow>,
    /// Commit summaries by chunk (topology row / `SUMMARY_CHUNK`), read only
    /// for rows near the visible range.
    summaries: HashMap<usize, Vec<CommitSummary>>,
    summary_task: Option<Task<()>>,
    builder: Option<GraphBuilder<u32>>,
    /// Topology rows laid out, so `rows` holds this many plus the WIP row.
    laid_out: usize,
    pub has_wip: bool,
    pub head_row: Option<u32>,
    pub loading: bool,
    /// A topology walk is running; it lays out the WIP row itself.
    reloading: bool,
    pub max_lane_count: u16,
    pub error: Option<SharedString>,
    /// Topology rows the list showed last.
    visible: std::ops::Range<usize>,
    generation: u64,
    #[cfg(test)]
    pub topology_loads: usize,
}

pub enum RowContent<'a> {
    Wip,
    Commit {
        row: u32,
        oid: Oid,
        /// `None` until the chunk holding the row has been read.
        summary: Option<&'a CommitSummary>,
    },
}

impl HistoryState {
    pub fn display_count(&self) -> usize {
        self.rows.len()
    }

    fn wip_offset(&self) -> usize {
        usize::from(self.has_wip)
    }

    pub fn row_content(&self, display: usize) -> Option<RowContent<'_>> {
        if self.has_wip && display == 0 {
            return Some(RowContent::Wip);
        }
        let row = display.checked_sub(self.wip_offset())?;
        if row >= self.laid_out {
            return None;
        }
        let oid = *self.topology.as_ref()?.oids.get(row)?;
        Some(RowContent::Commit {
            row: row as u32,
            oid,
            summary: self.summary(row),
        })
    }

    /// The summary of a topology row, when its chunk is loaded.
    pub fn summary(&self, row: usize) -> Option<&CommitSummary> {
        self.summaries
            .get(&(row / SUMMARY_CHUNK))?
            .get(row % SUMMARY_CHUNK)
    }

    /// The summary of `oid`, when the chunk holding its row is loaded.
    pub fn summary_of(&self, oid: Oid) -> Option<&CommitSummary> {
        let row = *self.topology.as_ref()?.row_by_oid.get(&oid)?;
        self.summary(row as usize)
    }

    #[cfg(test)]
    pub fn summary_count(&self) -> usize {
        self.summaries.values().map(Vec::len).sum()
    }

    pub fn display_of_row(&self, row: u32) -> usize {
        row as usize + self.wip_offset()
    }

    pub fn display_of_oid(&self, oid: Oid) -> Option<usize> {
        let row = *self.topology.as_ref()?.row_by_oid.get(&oid)?;
        Some(self.display_of_row(row))
    }

    pub fn display_of_selection(&self, selection: &Selection) -> Option<usize> {
        match selection {
            Selection::Wip => self.has_wip.then_some(0),
            Selection::Commit(oid) | Selection::Compare { target: oid, .. } => {
                self.display_of_oid(*oid)
            }
            Selection::Stash { .. }
            | Selection::PullRequest(_)
            | Selection::WorkflowRun(_)
            | Selection::Issue(_) => None,
        }
    }

    pub fn head_display(&self) -> Option<usize> {
        self.head_row.map(|row| self.display_of_row(row))
    }

    pub fn total_rows(&self) -> usize {
        self.topology
            .as_ref()
            .map_or(0, |topology| topology.oids.len())
    }

    pub fn has_more(&self) -> bool {
        self.laid_out < self.total_rows()
    }

    pub fn parent_count(&self, row: u32) -> usize {
        self.topology
            .as_ref()
            .and_then(|topology| topology.parents.get(row as usize))
            .map_or(0, |parents| parents.len())
    }

    fn apply_layout(&mut self, layout: Layout, has_wip: bool) {
        self.max_lane_count = layout
            .rows
            .iter()
            .map(|row| row.lane_count)
            .max()
            .unwrap_or(0);
        self.rows = layout.rows;
        self.builder = Some(layout.builder);
        self.laid_out = layout.laid_out;
        self.has_wip = has_wip;
    }

    /// Chunks holding the rows around `rows` that aren't loaded yet.
    fn missing_chunks(&self, rows: &std::ops::Range<usize>) -> Vec<usize> {
        let end = (rows.end + PREFETCH_ROWS).min(self.total_rows());
        let first = rows.start.saturating_sub(PREFETCH_ROWS) / SUMMARY_CHUNK;
        (first..end.div_ceil(SUMMARY_CHUNK))
            .filter(|chunk| !self.summaries.contains_key(chunk))
            .collect()
    }

    /// Drops the summaries far from `rows` once too many are held, except
    /// HEAD's, which dialogs about the current commit look up, and the top
    /// rows', which the list renders to measure a row. Evicting only above
    /// the cap keeps two far-apart ranges rendered in turn from evicting each
    /// other's summaries forever.
    fn evict_summaries(&mut self, rows: &std::ops::Range<usize>) {
        if self.summaries.len() * SUMMARY_CHUNK <= 2 * RETAINED_ROWS {
            return;
        }
        let first = rows.start.saturating_sub(RETAINED_ROWS) / SUMMARY_CHUNK;
        let last = (rows.end + RETAINED_ROWS) / SUMMARY_CHUNK;
        let top_chunks = PREFETCH_ROWS.div_ceil(SUMMARY_CHUNK);
        let head_chunk = self.head_row.map(|row| row as usize / SUMMARY_CHUNK);
        self.summaries.retain(|&chunk, _| {
            (first..=last).contains(&chunk) || chunk <= top_chunks || Some(chunk) == head_chunk
        });
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileSource {
    Commit(Oid),
    Stash(Oid),
    Compare {
        base: Oid,
        target: Oid,
    },
    /// A file of a pull request, as GitHub shows its diff.
    PullRequest(u64),
    Staged,
    Unstaged,
    Conflict,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenFile {
    pub source: FileSource,
    pub path: String,
    pub force: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileInspection {
    pub path: String,
    pub blame: bool,
}

#[derive(Default)]
pub struct DetailsState {
    pub oid: Option<Oid>,
    pub details: Option<Arc<CommitDetails>>,
    pub loading: bool,
    pub error: Option<SharedString>,
}

#[derive(Default)]
pub struct CompareState {
    pub details: Option<Arc<CompareDetails>>,
    pub loading: bool,
    pub error: Option<SharedString>,
}

pub struct Repository {
    location: RepoLocation,
    snapshot: Option<Arc<RepoSnapshot>>,
    status: Arc<WorkingTreeStatus>,
    history: HistoryState,
    selection: Option<Selection>,
    details: DetailsState,
    compare: CompareState,
    open_file: Option<OpenFile>,
    inspection: Option<FileInspection>,
    load_error: Option<SharedString>,
    background_error: Option<SharedString>,
    operation: Option<RunningOperation>,
    generation: u64,
    /// What the refresh in flight reads. A newer refresh drops its result,
    /// so it reads this too.
    refresh_scope: RefreshScope,
    details_generation: u64,
    refresh_task: Task<()>,
    history_task: Task<()>,
    details_task: Task<()>,
    operation_task: Task<()>,
    after_operation: Option<AfterOperation>,
    /// The profile the next operation runs with instead of the active one.
    next_profile: Option<Profile>,
    watcher: Option<(notify::RecommendedWatcher, Task<()>)>,
    /// Whether the repository's tab is shown. Hidden tabs aren't watched:
    /// showing one re-reads it instead.
    shown: bool,
    /// A repository restored in a hidden tab stays unread until it is shown
    /// or loaded in the background.
    load_started: bool,
    /// How the repository was opened, until its first load is reported.
    open_report: Option<OpenReport>,
    /// Starts when the tab is first shown, so restoring many tabs doesn't
    /// fetch them all at once.
    auto_fetch_task: Option<Task<()>>,
    undo_stack: Vec<UndoEntry>,
    redo_stack: Vec<UndoEntry>,
    stale_undo_pins: StaleUndoPins,
    pending_sequence: Option<PendingUndo>,
    /// Git's checks of commit signatures, kept until something they depend
    /// on changes.
    signatures: HashMap<Oid, SignatureState>,
    /// `signing::signing_digest` of the state `signatures` were checked in.
    signatures_digest: u64,
    signature_task: Task<()>,
    _subscriptions: Vec<Subscription>,
}

/// Times the first load of a repository opened in a tab, for telemetry.
struct OpenReport {
    source: RepositorySource,
    started: Option<Instant>,
    snapshot_ms: Option<u64>,
}

/// How an operation ended, for telemetry, and its error when it failed.
/// Mirrors the decisions `finish_operation` offers.
fn telemetry_outcome<'a>(
    operation: &Operation,
    result: &'a Result<OperationResult, GitError>,
) -> (TelemetryOutcome, Option<&'a GitError>) {
    let error = match result {
        Ok(OperationResult {
            outcome: OperationOutcome::StashPopConflicted,
            ..
        }) => return (TelemetryOutcome::Conflict, None),
        Ok(_) => return (TelemetryOutcome::Succeeded, None),
        Err(error) => error,
    };
    let outcome = match (error.command_kind(), operation) {
        (Some(CommandErrorKind::Cancelled), _) => TelemetryOutcome::Cancelled,
        (Some(CommandErrorKind::Conflict), _) => TelemetryOutcome::Conflict,
        (Some(CommandErrorKind::WouldOverwrite), Operation::Switch(_))
        | (Some(CommandErrorKind::NotFullyMerged), Operation::DeleteBranch { .. }) => {
            TelemetryOutcome::NeedsDecision
        }
        (_, Operation::RemoveWorktree { force: false, .. }) if matches!(error, GitError::Command(command) if command.stderr.contains("--force")) => {
            TelemetryOutcome::NeedsDecision
        }
        _ => TelemetryOutcome::Failed,
    };
    (outcome, Some(error))
}

type AfterOperation = Box<dyn FnOnce(&mut Repository, bool, &mut Context<Repository>)>;

pub struct RunningOperation {
    pub label: SharedString,
    pub progress: Option<Progress>,
    pub cancel: Arc<AtomicBool>,
    pub is_network: bool,
    pub interactive: bool,
    pub started: Instant,
}

#[derive(Clone, Debug)]
pub struct OperationError {
    pub kind: Option<CommandErrorKind>,
    pub summary: String,
    pub details: String,
    pub remote: Option<String>,
    pub is_network: bool,
    /// The GitHub login whose sign-in the remote rejected: authentication
    /// failed on an HTTPS github.com remote of a signed-in profile.
    pub github_login: Option<String>,
    /// The repository's object format, when the operation ran in one.
    pub object_format: Option<ryft_git::ObjectFormat>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    StashAndSwitch(SwitchTarget),
    ForceDeleteBranch(String),
    ForceRemoveWorktree(PathBuf),
}

/// A button offered next to a success notification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SuccessAction {
    Undo,
    Redo,
    /// Opens the repository at this absolute path.
    Open(SharedString),
}

#[derive(Clone, Debug)]
pub enum RepositoryEvent {
    OperationSucceeded {
        message: SharedString,
        action: Option<SuccessAction>,
    },
    #[cfg(feature = "compose-commits-preview")]
    Composed {
        outcome: Arc<ryft_git::ComposeOutcome>,
        action: Option<SuccessAction>,
    },
    OperationFailed {
        label: SharedString,
        error: OperationError,
    },
    NeedsDecision(Decision),
    Warning(SharedString),
}

impl EventEmitter<RepositoryEvent> for Repository {}

struct OperationResult {
    outcome: OperationOutcome,
    head: Option<Oid>,
    /// Whether a squash merge staged changes.
    squash_staged: bool,
    pending_tokens: Vec<PendingToken>,
    pending_passphrases: Vec<PendingPassphrase>,
    undo_entry: Option<UndoEntry>,
}

/// The result of a background operation, plus the undo capture of a merge,
/// rebase, cherry-pick or revert that stopped with conflicts and only
/// becomes an undo entry once `Continue` finishes it.
struct OperationRun {
    result: Result<OperationResult, GitError>,
    pending_sequence: Option<PendingUndo>,
}

struct Layout {
    rows: Vec<GraphRow>,
    builder: GraphBuilder<u32>,
    laid_out: usize,
}

/// Lays out topology rows `start..end` after the rows `builder` has seen.
/// It only reads `topology.parents`, so it costs no git reads.
fn lay_out(
    topology: &Topology,
    start: usize,
    end: usize,
    mut builder: GraphBuilder<u32>,
) -> Layout {
    let end = end.min(topology.oids.len());
    let mut rows = Vec::with_capacity(end.saturating_sub(start));
    for (row, parents) in topology.parents.iter().enumerate().take(end).skip(start) {
        rows.push(builder.push(row as u32, parents));
    }
    Layout {
        rows,
        builder,
        laid_out: end,
    }
}

/// Lays out the WIP row, when there is one, and topology rows `..end`. The
/// WIP row takes a lane above HEAD and so shifts the lanes below it.
fn lay_out_from_top(
    topology: &Topology,
    head_row: Option<u32>,
    has_wip: bool,
    end: usize,
) -> Layout {
    let mut builder = GraphBuilder::new();
    let wip_row = has_wip.then(|| builder.push(WIP_ID, head_row.as_slice()));
    let mut layout = lay_out(topology, 0, end, builder);
    if let Some(wip_row) = wip_row {
        layout.rows.insert(0, wip_row);
    }
    layout
}

fn load_summary_chunks(
    workdir: &Path,
    topology: &Topology,
    chunks: &[usize],
) -> Result<Vec<(usize, Vec<CommitSummary>)>, GitError> {
    chunks
        .iter()
        .map(|&chunk| {
            let start = (chunk * SUMMARY_CHUNK).min(topology.oids.len());
            let end = (start + SUMMARY_CHUNK).min(topology.oids.len());
            Ok((
                chunk,
                load_commit_summaries(workdir, &topology.oids[start..end])?,
            ))
        })
        .collect()
}

impl Repository {
    /// Creates the repository without reading it: `show` or
    /// `load_in_background` starts that.
    pub fn new(location: RepoLocation, cx: &mut Context<Self>) -> Self {
        let signatures_digest = cx.try_global::<AppServices>().map_or(0, |services| {
            signing::signing_digest(&services.profiles.profiles, &services.signing_tools)
        });
        let subscriptions =
            vec![cx.observe_global::<AppServices>(|this, cx| this.signing_changed(cx))];
        let workdir = location.workdir.clone();
        let stale_undo_pins: StaleUndoPins = Arc::new(LazyLock::new(Box::new(move || {
            ryft_git::clear_undo_pins(&workdir).log_err();
        })));
        Self {
            location,
            snapshot: None,
            status: Arc::default(),
            history: HistoryState::default(),
            selection: None,
            details: DetailsState::default(),
            compare: CompareState::default(),
            open_file: None,
            inspection: None,
            load_error: None,
            background_error: None,
            operation: None,
            generation: 0,
            refresh_scope: RefreshScope::default(),
            details_generation: 0,
            refresh_task: Task::ready(()),
            history_task: Task::ready(()),
            details_task: Task::ready(()),
            operation_task: Task::ready(()),
            after_operation: None,
            next_profile: None,
            watcher: None,
            shown: false,
            load_started: false,
            open_report: None,
            auto_fetch_task: None,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            stale_undo_pins,
            pending_sequence: None,
            signatures: HashMap::new(),
            signatures_digest,
            signature_task: Task::ready(()),
            _subscriptions: subscriptions,
        }
    }

    /// Fetches once after opening when `fetch_on_open` is set, then every
    /// `auto_fetch_minutes` while no other operation runs. The interval is
    /// re-read each minute so settings changes apply without reopening.
    fn start_auto_fetch(cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            // At launch the repository can open before the login-shell PATH
            // lookup has found git.
            while cx.update(|cx| {
                let services = AppServices::global(cx);
                services.git.is_none() && services.git_error.is_none()
            }) {
                cx.background_executor()
                    .timer(Duration::from_millis(100))
                    .await;
            }
            let fetch_on_open = cx.update(|cx| AppServices::global(cx).settings.fetch_on_open);
            if fetch_on_open
                && this
                    .update(cx, |this, cx| {
                        this.run_operation(Operation::Fetch, false, cx)
                    })
                    .is_err()
            {
                return;
            }
            let mut idle_minutes = 0;
            loop {
                cx.background_executor()
                    .timer(Duration::from_secs(60))
                    .await;
                idle_minutes += 1;
                let interval = cx.update(|cx| AppServices::global(cx).settings.auto_fetch_minutes);
                if interval == 0 || idle_minutes < interval {
                    continue;
                }
                idle_minutes = 0;
                let fetched = this.update(cx, |this, cx| {
                    if this.operation.is_none() {
                        this.run_operation(Operation::Fetch, false, cx);
                    }
                });
                if fetched.is_err() {
                    return;
                }
            }
        })
    }

    pub fn location(&self) -> &RepoLocation {
        &self.location
    }

    pub fn workdir(&self) -> &Path {
        &self.location.workdir
    }

    pub fn name(&self) -> SharedString {
        self.location
            .workdir
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.location.workdir.display().to_string())
            .into()
    }

    pub fn snapshot(&self) -> Option<&Arc<RepoSnapshot>> {
        self.snapshot.as_ref()
    }

    pub fn status(&self) -> &Arc<WorkingTreeStatus> {
        &self.status
    }

    pub fn history(&self) -> &HistoryState {
        &self.history
    }

    pub fn selection(&self) -> Option<Selection> {
        self.selection
    }

    pub fn details(&self) -> &DetailsState {
        &self.details
    }

    /// Git's check of `oid`'s signature, once one was started.
    pub fn signature(&self, oid: Oid) -> Option<&SignatureState> {
        self.signatures.get(&oid)
    }

    /// Checks the selected commit's signature again after profiles, their
    /// keys or the signing programs changed.
    fn signing_changed(&mut self, cx: &mut Context<Self>) {
        let Some(services) = cx.try_global::<AppServices>() else {
            return;
        };
        let digest = signing::signing_digest(&services.profiles.profiles, &services.signing_tools);
        if digest == self.signatures_digest {
            return;
        }
        self.signatures_digest = digest;
        self.signatures.clear();
        if let Some(oid) = self.signed_selection() {
            self.verify_signature(oid, cx);
        }
        cx.notify();
    }

    /// The selected commit, when its loaded details show it is signed.
    fn signed_selection(&self) -> Option<Oid> {
        let Some(Selection::Commit(oid)) = self.selection else {
            return None;
        };
        self.details
            .details
            .as_ref()
            .is_some_and(|details| details.oid == oid && details.signature_format.is_some())
            .then_some(oid)
    }

    fn verify_signature(&mut self, oid: Oid, cx: &mut Context<Self>) {
        // Starting a check drops the previous one, which then never finishes.
        self.signatures
            .retain(|_, state| !matches!(state, SignatureState::Checking));
        let Some(services) = cx.try_global::<AppServices>() else {
            return;
        };
        let Some(git) = services.git.clone() else {
            self.signatures.insert(
                oid,
                SignatureState::Failed("Git isn't available yet.".into()),
            );
            cx.notify();
            return;
        };
        self.signatures.insert(oid, SignatureState::Checking);
        let profiles = services.profiles.profiles.clone();
        let tools = services.signing_tools.clone();
        let config_dir = services.config.directory().to_path_buf();
        let workdir = self.location.workdir.clone();
        let task = cx.background_spawn(async move {
            let context = signing::verification_context(&profiles, &tools, &config_dir);
            ryft_git::verify_commit(&git, &workdir, oid, &context)
        });
        self.signature_task = cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                let state = match result {
                    Ok(signature) => SignatureState::Checked(signature.map(Arc::new)),
                    Err(error) => SignatureState::Failed(error.to_string().into()),
                };
                this.signatures.insert(oid, state);
                cx.notify();
            })
            .log_err();
        });
    }

    pub fn compare(&self) -> &CompareState {
        &self.compare
    }

    pub fn load_error(&self) -> Option<&SharedString> {
        self.load_error.as_ref()
    }

    pub fn refresh(&mut self, scope: RefreshScope, cx: &mut Context<Self>) {
        if !self.load_started {
            self.load_started = true;
            let cleanup = self.stale_undo_pins.clone();
            cx.background_spawn(async move {
                LazyLock::force(&cleanup);
            })
            .detach();
            if let Some(report) = &mut self.open_report {
                report.started = Some(Instant::now());
            }
        }
        // A status-only refresh from the watcher must not drop the refs a
        // switch's refresh was still reading.
        let scope = scope.union(self.refresh_scope);
        self.refresh_scope = scope;
        self.generation += 1;
        let generation = self.generation;
        let workdir = self.location.workdir.clone();
        let task = cx.background_spawn(async move {
            let snapshot = if scope.refs {
                Some(load_snapshot(&workdir).map(Arc::new))
            } else {
                None
            };
            let status = if scope.status {
                Some(load_status(&workdir).map(Arc::new))
            } else {
                None
            };
            (snapshot, status)
        });
        self.refresh_task = cx.spawn(async move |this, cx| {
            let (snapshot, status) = task.await;
            this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                this.refresh_scope = RefreshScope::default();
                this.apply_refresh(snapshot, status, cx);
            })
            .log_err();
        });
    }

    fn apply_refresh(
        &mut self,
        snapshot: Option<Result<Arc<RepoSnapshot>, GitError>>,
        status: Option<Result<Arc<WorkingTreeStatus>, GitError>>,
        cx: &mut Context<Self>,
    ) {
        let first_load = self.snapshot.is_none();
        let mut refs_changed = false;
        match snapshot {
            Some(Ok(snapshot)) => {
                refs_changed = self
                    .snapshot
                    .as_ref()
                    .is_none_or(|previous| previous.refs_fingerprint != snapshot.refs_fingerprint);
                // A sequence finished or aborted outside Ryft leaves nothing for
                // Continue to finish.
                if snapshot.state == SequenceState::Clean {
                    self.pending_sequence = None;
                }
                self.snapshot = Some(snapshot);
                if first_load
                    && let Some(report) = &mut self.open_report
                    && let Some(started) = report.started
                {
                    report.snapshot_ms = Some(telemetry::duration_ms(started.elapsed()));
                }
                self.load_error = None;
            }
            Some(Err(error)) => {
                self.load_error = Some(error.to_string().into());
            }
            None => {}
        }
        match status {
            Some(Ok(status)) => self.status = status,
            Some(Err(error)) => {
                self.load_error = Some(error.to_string().into());
            }
            None => {}
        }
        if self.snapshot.is_some() {
            // A walk that is already running for the first load is still
            // current, so only a refs change restarts it.
            let missing = self.history.topology.is_none() && !self.history.reloading;
            if refs_changed || first_load || missing {
                self.reload_history(cx);
            } else {
                self.sync_wip_row(cx);
            }
        }
        cx.notify();
    }

    /// Walks the whole history again, for a refs change or a setting that
    /// changes which refs are shown.
    pub fn reload_history(&mut self, cx: &mut Context<Self>) {
        let Some(snapshot) = self.snapshot.clone() else {
            return;
        };
        self.history.generation += 1;
        let generation = self.history.generation;
        self.history.loading = true;
        self.history.reloading = true;
        #[cfg(test)]
        {
            self.history.topology_loads += 1;
        }
        let workdir = self.location.workdir.clone();
        let include_remotes = cx
            .try_global::<AppServices>()
            .is_none_or(|services| services.settings.show_remote_branches);
        let has_wip = !self.status.is_clean();
        let head_oid = snapshot.head_oid();
        // Laying out and reading what the list showed before keeps a refresh
        // from shortening the list or flashing placeholder rows.
        let visible = self.history.visible.clone();
        let layout_end = self
            .history
            .laid_out
            .max(visible.end + PREFETCH_ROWS)
            .max(LAYOUT_BATCH);
        let task = cx.background_spawn(async move {
            let topology = Arc::new(load_topology(&workdir, include_remotes)?);
            let head_row = head_oid.and_then(|oid| topology.row_by_oid.get(&oid).copied());
            let layout = lay_out_from_top(&topology, head_row, has_wip, layout_end);
            let mut chunks: Vec<usize> = (0..PREFETCH_ROWS.div_ceil(SUMMARY_CHUNK)).collect();
            let around_visible = visible.start.saturating_sub(PREFETCH_ROWS) / SUMMARY_CHUNK
                ..(visible.end + PREFETCH_ROWS).div_ceil(SUMMARY_CHUNK);
            for chunk in around_visible {
                if !chunks.contains(&chunk) {
                    chunks.push(chunk);
                }
            }
            let summaries = load_summary_chunks(&workdir, &topology, &chunks)?;
            Ok::<_, GitError>((topology, head_row, layout, summaries))
        });
        self.history_task = cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                if this.history.generation != generation {
                    return;
                }
                let history = &mut this.history;
                history.loading = false;
                history.reloading = false;
                match result {
                    Ok((topology, head_row, layout, summaries)) => {
                        history.apply_layout(layout, has_wip);
                        history.head_row = head_row;
                        // Rows of the new topology don't match the old ones.
                        history.summary_task = None;
                        history.summaries = summaries.into_iter().collect();
                        history.topology = Some(topology);
                        history.error = None;
                        this.fix_selection_after_layout(cx);
                        this.sync_wip_row(cx);
                        this.report_open(cx);
                    }
                    Err(error) => history.error = Some(error.to_string().into()),
                }
                cx.notify();
            })
            .log_err();
        });
        cx.notify();
    }

    /// Adds or removes the WIP row after the working tree turned dirty or
    /// clean. The topology and the loaded summaries stay; only the lanes are
    /// laid out again, since the WIP row shifts them.
    fn sync_wip_row(&mut self, cx: &mut Context<Self>) {
        let has_wip = !self.status.is_clean();
        // A running walk lays out the WIP row and calls this when it lands.
        if self.history.reloading || has_wip == self.history.has_wip {
            return;
        }
        let Some(topology) = self.history.topology.clone() else {
            return;
        };
        self.history.generation += 1;
        let generation = self.history.generation;
        self.history.loading = true;
        let head_row = self.history.head_row;
        let end = self.history.laid_out;
        let task =
            cx.background_spawn(async move { lay_out_from_top(&topology, head_row, has_wip, end) });
        self.history_task = cx.spawn(async move |this, cx| {
            let layout = task.await;
            this.update(cx, |this, cx| {
                if this.history.generation != generation {
                    return;
                }
                this.history.loading = false;
                this.history.apply_layout(layout, has_wip);
                this.fix_selection_after_layout(cx);
                // The working tree may have changed again meanwhile.
                this.sync_wip_row(cx);
                cx.notify();
            })
            .log_err();
        });
    }

    /// Selects WIP or HEAD on the first load and when the selected commit
    /// left the history (a rebase or reset can drop it), and moves the
    /// selection from WIP to HEAD when the WIP row disappears.
    fn fix_selection_after_layout(&mut self, cx: &mut Context<Self>) {
        let history = &self.history;
        let Some(topology) = history.topology.as_ref() else {
            return;
        };
        let head_oid = history
            .head_row
            .and_then(|row| topology.oids.get(row as usize).copied());
        let orphaned = matches!(
            &self.selection,
            Some(Selection::Commit(oid)) if !topology.row_by_oid.contains_key(oid)
        );
        if self.selection.is_none() || orphaned {
            let initial = if history.has_wip {
                Some(Selection::Wip)
            } else {
                head_oid.map(Selection::Commit)
            };
            if let Some(selection) = initial {
                self.apply_selection(selection, cx);
            }
        } else if self.selection == Some(Selection::Wip)
            && !history.has_wip
            && let Some(oid) = head_oid
        {
            self.apply_selection(Selection::Commit(oid), cx);
        }
    }

    /// Called while rendering the visible display rows; lays out rows ahead
    /// of them and reads the summaries around them, only when needed.
    pub fn request_rows(&mut self, visible: std::ops::Range<usize>, cx: &mut Context<Self>) {
        let offset = self.history.wip_offset();
        let rows = visible.start.saturating_sub(offset)..visible.end.saturating_sub(offset);
        self.history.visible = rows.clone();
        if !self.history.loading
            && self.history.has_more()
            && rows.end + PREFETCH_ROWS > self.history.laid_out
        {
            self.lay_out_until(self.history.laid_out + LAYOUT_BATCH, cx);
        }
        self.load_summaries(rows, cx);
    }

    /// Lays out rows until `row` (a topology row) is laid out, without
    /// reading the commits on the way.
    pub fn ensure_row_laid_out(&mut self, row: usize, cx: &mut Context<Self>) {
        if row < self.history.laid_out || self.history.loading {
            return;
        }
        let target = (row / LAYOUT_BATCH + 1) * LAYOUT_BATCH;
        self.lay_out_until(target, cx);
    }

    fn lay_out_until(&mut self, target: usize, cx: &mut Context<Self>) {
        let (Some(topology), Some(builder)) =
            (self.history.topology.clone(), self.history.builder.take())
        else {
            return;
        };
        self.history.loading = true;
        let generation = self.history.generation;
        let start = self.history.laid_out;
        let task = cx.background_spawn(async move { lay_out(&topology, start, target, builder) });
        self.history_task = cx.spawn(async move |this, cx| {
            let layout = task.await;
            this.update(cx, |this, cx| {
                if this.history.generation != generation {
                    return;
                }
                let history = &mut this.history;
                history.loading = false;
                history.max_lane_count = layout
                    .rows
                    .iter()
                    .map(|row| row.lane_count)
                    .max()
                    .unwrap_or(0)
                    .max(history.max_lane_count);
                history.rows.extend(layout.rows);
                history.builder = Some(layout.builder);
                history.laid_out = layout.laid_out;
                cx.notify();
            })
            .log_err();
        });
    }

    /// Reads the summaries of the rows around `rows` (topology rows) that
    /// aren't loaded, one batch at a time, and drops those far away.
    fn load_summaries(&mut self, rows: std::ops::Range<usize>, cx: &mut Context<Self>) {
        let history = &mut self.history;
        // After a failed read the list shows the error instead of retrying
        // on every frame; the next reload clears it.
        if history.summary_task.is_some() || history.error.is_some() {
            return;
        }
        let Some(topology) = history.topology.clone() else {
            return;
        };
        let chunks = history.missing_chunks(&rows);
        if chunks.is_empty() {
            return;
        }
        history.evict_summaries(&rows);
        let workdir = self.location.workdir.clone();
        let task = cx.background_spawn({
            let topology = topology.clone();
            async move { load_summary_chunks(&workdir, &topology, &chunks) }
        });
        self.history.summary_task = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                let history = &mut this.history;
                // A reload replaced the topology and dropped this task's rows.
                if !history
                    .topology
                    .as_ref()
                    .is_some_and(|current| Arc::ptr_eq(current, &topology))
                {
                    return;
                }
                history.summary_task = None;
                match result {
                    Ok(chunks) => history.summaries.extend(chunks),
                    Err(error) => history.error = Some(error.to_string().into()),
                }
                cx.notify();
            })
            .log_err();
        }));
    }

    /// Selects what the user picked; counted for telemetry.
    pub fn select(&mut self, selection: Selection, cx: &mut Context<Self>) {
        if matches!(selection, Selection::Commit(_)) && self.selection != Some(selection) {
            ryft_telemetry::counters::count_commit_selected();
        }
        let view = match selection {
            Selection::Compare { .. } => Some(View::CompareCommits),
            Selection::PullRequest(_) => Some(View::PullRequest),
            Selection::Issue(_) => Some(View::Issue),
            Selection::WorkflowRun(_) => Some(View::ActionsLogs),
            Selection::Wip | Selection::Commit(_) | Selection::Stash { .. } => None,
        };
        if let Some(view) = view
            && self.selection != Some(selection)
        {
            telemetry::view_opened(view, cx);
        }
        self.apply_selection(selection, cx);
    }

    fn apply_selection(&mut self, selection: Selection, cx: &mut Context<Self>) {
        if self.selection == Some(selection) {
            return;
        }
        // A file opened from a comparison belongs to its pair of trees, which
        // another direction or mode replaces.
        if matches!(
            self.open_file,
            Some(OpenFile {
                source: FileSource::Compare { .. },
                ..
            })
        ) {
            self.open_file = None;
        }
        self.selection = Some(selection);
        if let Selection::Compare { base, target, mode } = selection {
            self.load_compare(base, target, mode, cx);
            cx.notify();
            return;
        }
        self.compare = CompareState::default();
        match selection.oid() {
            Some(oid) => self.load_details(oid, cx),
            None => {
                self.details_generation += 1;
                self.details = DetailsState::default();
                self.details_task = Task::ready(());
            }
        }
        cx.notify();
    }

    pub fn reload_details(&mut self, cx: &mut Context<Self>) {
        match self.selection {
            Some(Selection::Compare { base, target, mode }) => {
                self.load_compare(base, target, mode, cx)
            }
            selection => {
                if let Some(oid) = selection.and_then(|selection| selection.oid()) {
                    self.load_details(oid, cx);
                }
            }
        }
    }

    /// Shares `details_generation` with `load_details`, so whichever of the
    /// two was started last wins.
    fn load_compare(&mut self, base: Oid, target: Oid, mode: CompareMode, cx: &mut Context<Self>) {
        self.details_generation += 1;
        let generation = self.details_generation;
        self.details = DetailsState::default();
        self.compare = CompareState {
            details: None,
            loading: true,
            error: None,
        };
        let workdir = self.location.workdir.clone();
        let task = cx.background_spawn(async move { load_compare(&workdir, base, target, mode) });
        self.details_task = cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                if this.details_generation != generation {
                    return;
                }
                this.compare.loading = false;
                match result {
                    Ok(details) => this.compare.details = Some(Arc::new(details)),
                    Err(error) => this.compare.error = Some(error.to_string().into()),
                }
                cx.notify();
            })
            .log_err();
        });
    }

    fn load_details(&mut self, oid: Oid, cx: &mut Context<Self>) {
        self.details_generation += 1;
        let generation = self.details_generation;
        self.details = DetailsState {
            oid: Some(oid),
            details: None,
            loading: true,
            error: None,
        };
        let workdir = self.location.workdir.clone();
        let task = cx.background_spawn(async move { load_commit_details(&workdir, oid) });
        self.details_task = cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                if this.details_generation != generation {
                    return;
                }
                this.details.loading = false;
                match result {
                    Ok(details) => {
                        let verify = details.signature_format.is_some()
                            && this.selection == Some(Selection::Commit(oid))
                            && !this.signatures.contains_key(&oid);
                        this.details.details = Some(Arc::new(details));
                        if verify {
                            this.verify_signature(oid, cx);
                        }
                    }
                    Err(error) => this.details.error = Some(error.to_string().into()),
                }
                cx.notify();
            })
            .log_err();
        });
    }

    pub fn select_head(&mut self, cx: &mut Context<Self>) {
        if let Some(oid) = self
            .snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.head_oid())
        {
            self.select(Selection::Commit(oid), cx);
        }
    }

    pub fn open_file(&self) -> Option<&OpenFile> {
        self.open_file.as_ref()
    }

    pub fn set_open_file(&mut self, open_file: Option<OpenFile>, cx: &mut Context<Self>) {
        if self.open_file != open_file {
            self.open_file = open_file;
            cx.notify();
        }
    }

    pub fn inspection(&self) -> Option<&FileInspection> {
        self.inspection.as_ref()
    }

    /// Shows a file's history or blame in the center pane.
    pub fn inspect_file(&mut self, inspection: Option<FileInspection>, cx: &mut Context<Self>) {
        if let Some(inspection) = &inspection
            && self.inspection.as_ref().map(|shown| shown.blame) != Some(inspection.blame)
        {
            let view = if inspection.blame {
                View::Blame
            } else {
                View::FileHistory
            };
            telemetry::view_opened(view, cx);
        }
        if inspection.is_some() {
            self.open_file = None;
        }
        self.inspection = inspection;
        cx.notify();
    }

    pub fn operation(&self) -> Option<&RunningOperation> {
        self.operation.as_ref()
    }

    pub fn run(&mut self, operation: Operation, cx: &mut Context<Self>) {
        self.run_operation(operation, true, cx);
    }

    pub fn undo_entry(&self) -> Option<&UndoEntry> {
        self.undo_stack.last()
    }

    pub fn redo_entry(&self) -> Option<&UndoEntry> {
        self.redo_stack.last()
    }

    pub fn undo_label(&self) -> Option<&str> {
        self.undo_stack.last().map(UndoEntry::label)
    }

    pub fn redo_label(&self) -> Option<&str> {
        self.redo_stack.last().map(UndoEntry::label)
    }

    pub fn undo(&mut self, cx: &mut Context<Self>) {
        match self.undo_stack.last().cloned() {
            Some(entry) => self.run(Operation::Undo(entry), cx),
            None => cx.emit(RepositoryEvent::Warning("Nothing to undo".into())),
        }
    }

    pub fn redo(&mut self, cx: &mut Context<Self>) {
        match self.redo_stack.last().cloned() {
            Some(entry) => self.run(Operation::Redo(entry), cx),
            None => cx.emit(RepositoryEvent::Warning("Nothing to redo".into())),
        }
    }

    /// Runs `operation` and then calls `then` with whether it succeeded.
    pub fn run_then(
        &mut self,
        operation: Operation,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Repository, bool, &mut Context<Repository>) + 'static,
    ) {
        if self.operation.is_some() {
            self.run_operation(operation, true, cx);
            return;
        }
        self.after_operation = Some(Box::new(then));
        self.run_operation(operation, true, cx);
        if self.operation.is_none() {
            self.after_operation = None;
        }
    }

    /// Runs `operation` with `profile` instead of the active one, without
    /// switching profiles, then calls `then` with whether it succeeded.
    pub fn run_as_then(
        &mut self,
        profile: Profile,
        operation: Operation,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Repository, bool, &mut Context<Repository>) + 'static,
    ) {
        self.next_profile = Some(profile);
        self.run_then(operation, cx, then);
        self.next_profile = None;
    }

    /// Runs one mutating git command at a time. `interactive` is false for
    /// background work (auto-fetch) that must not prompt or notify.
    pub fn run_operation(
        &mut self,
        operation: Operation,
        interactive: bool,
        cx: &mut Context<Self>,
    ) {
        let label: SharedString = operation.label().into();
        if let Some(running) = &self.operation {
            if interactive {
                cx.emit(RepositoryEvent::Warning(
                    format!("Wait for “{}” to finish", running.label).into(),
                ));
            }
            return;
        }
        let services = cx.global::<AppServices>();
        let remote = self.remote_for(&operation);
        let Some(git) = services.git.clone() else {
            let summary = services
                .git_error
                .clone()
                .unwrap_or_else(|| "Git isn't available yet.".to_string());
            telemetry::operation_finished(
                &operation,
                interactive,
                TelemetryOutcome::Failed,
                Some(&GitError::GitNotFound),
                Duration::ZERO,
                cx,
            );
            cx.emit(RepositoryEvent::OperationFailed {
                label,
                error: OperationError {
                    kind: None,
                    details: summary.clone(),
                    summary,
                    remote,
                    is_network: operation.is_network(),
                    github_login: None,
                    object_format: None,
                },
            });
            return;
        };
        let profile = self
            .next_profile
            .take()
            .unwrap_or_else(|| services.active_profile().clone());
        let tokens = GitHubTokens::for_app(cx);
        let askpass = services.askpass.clone();
        let signing_tools = services.signing_tools.clone();
        // The servers the operation may contact, whose secrets its askpass
        // session gets: none for local operations.
        let remote_urls: Vec<String> = match self.snapshot.as_deref() {
            Some(snapshot) if operation.is_network() => match &operation {
                Operation::Fetch | Operation::LfsPull | Operation::SubmoduleUpdate { .. } => {
                    snapshot
                        .remotes
                        .iter()
                        .map(|remote| remote.url.clone())
                        .chain(
                            snapshot
                                .submodules
                                .iter()
                                .filter_map(|submodule| submodule.url.clone()),
                        )
                        .collect()
                }
                // A named remote, or a URL such as a fork's for a pull request.
                _ => remote
                    .as_ref()
                    .and_then(|remote| {
                        snapshot
                            .remote_url(remote)
                            .map(str::to_string)
                            .or_else(|| remote.contains("://").then(|| remote.clone()))
                    })
                    .into_iter()
                    .collect(),
            },
            _ => Vec::new(),
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let is_network = operation.is_network();
        self.operation = Some(RunningOperation {
            label: label.clone(),
            progress: None,
            cancel: cancel.clone(),
            is_network,
            interactive,
            started: Instant::now(),
        });
        let location = self.location.clone();
        let (progress_sender, progress_receiver) = smol::channel::unbounded::<Progress>();
        let background_operation = operation.clone();
        let stale_undo_pins = self.stale_undo_pins.clone();
        let pending_sequence = if matches!(operation, Operation::Continue(..)) {
            self.pending_sequence.take()
        } else {
            None
        };
        let task = cx.background_spawn(async move {
            let mut pending = pending_sequence;
            let result = (|| {
                let (context, session) = profile::exec_context(
                    &profile,
                    &remote_urls,
                    &tokens,
                    &signing_tools,
                    askpass.as_ref(),
                    interactive,
                )
                .map_err(|error| GitError::Invalid(error.to_string()))?;
                if !matches!(
                    background_operation,
                    Operation::Undo(_) | Operation::Redo(_) | Operation::Continue(..)
                ) {
                    LazyLock::force(&stale_undo_pins);
                    pending =
                        ryft_git::prepare_undo(&git, &location, &context, &background_operation)?;
                }
                let mut on_progress = move |progress: Progress| {
                    if progress_sender.try_send(progress).is_err() {
                        tracing::trace!("progress receiver closed");
                    }
                };
                let outcome = background_operation.run(
                    &git,
                    &location,
                    &context,
                    RunOptions {
                        stdin: None,
                        on_progress: Some(&mut on_progress),
                        cancel: Some(cancel),
                    },
                );
                if let Err(error) = &outcome {
                    signing::forget_rejected_passphrases(
                        error,
                        session.as_ref(),
                        &profile.id,
                        tokens.secrets(),
                    );
                }
                // Ryft's plan files must outlive a stopped rebase (Continue needs the
                // reword messages) and go away once no rebase is in progress.
                let ends_rebase = matches!(
                    background_operation,
                    Operation::InteractiveRebase { .. }
                        | Operation::Continue(..)
                        | Operation::Abort(_)
                        | Operation::Skip(_)
                );
                if ends_rebase && !location.git_dir.join("rebase-merge").exists() {
                    ryft_git::clear_rebase_plan(&location.git_dir).log_err();
                }
                let outcome = match outcome {
                    Ok(outcome) => outcome,
                    Err(error) => {
                        if !sequence_paused(&background_operation, &error) {
                            pending = None;
                        }
                        return Err(error);
                    }
                };
                let paused = matches!(background_operation, Operation::Continue(..))
                    && !ryft_git::sequence_finished(&location.workdir)?;
                let undo_entry = if paused {
                    None
                } else {
                    pending
                        .take()
                        .and_then(|pending| pending.finish(&location).log_err().flatten())
                };
                let head = match background_operation {
                    Operation::Commit { .. } => ryft_git::head_oid(&location.workdir)?,
                    _ => None,
                };
                let squash_staged = match background_operation {
                    Operation::Merge {
                        mode: MergeMode::Squash,
                        ..
                    } => ryft_git::index_differs_from_head(&location.workdir)?,
                    _ => false,
                };
                let (pending_tokens, pending_passphrases) = session
                    .map(|session| {
                        (
                            session.take_pending_tokens(),
                            session.take_pending_passphrases(),
                        )
                    })
                    .unwrap_or_default();
                Ok::<_, GitError>(OperationResult {
                    outcome,
                    head,
                    squash_staged,
                    pending_tokens,
                    pending_passphrases,
                    undo_entry,
                })
            })();
            OperationRun {
                result,
                pending_sequence: pending,
            }
        });
        self.operation_task = cx.spawn(async move |this, cx| {
            while let Ok(progress) = progress_receiver.recv().await {
                let updated = this.update(cx, |this, cx| {
                    if let Some(running) = &mut this.operation {
                        running.progress = Some(progress);
                        cx.notify();
                    }
                });
                if updated.is_err() {
                    return;
                }
            }
            let run = task.await;
            this.update(cx, |this, cx| {
                this.finish_operation(operation, label, remote, interactive, run, cx)
            })
            .log_err();
        });
        cx.notify();
    }

    fn finish_operation(
        &mut self,
        operation: Operation,
        label: SharedString,
        remote: Option<String>,
        interactive: bool,
        run: OperationRun,
        cx: &mut Context<Self>,
    ) {
        let started = self.operation.take().map(|running| running.started);
        // A hidden tab stays watched only while an operation runs in it.
        if !self.shown {
            self.watcher = None;
        }
        let OperationRun {
            result,
            pending_sequence,
        } = run;
        if pending_sequence.is_some() {
            self.pending_sequence = pending_sequence;
        }
        let succeeded = result.as_ref().is_ok_and(|result| match result.outcome {
            OperationOutcome::Done => true,
            #[cfg(feature = "compose-commits-preview")]
            OperationOutcome::Composed(_) => true,
            OperationOutcome::StashPopConflicted => false,
        });
        let (outcome, error) = telemetry_outcome(&operation, &result);
        telemetry::operation_finished(
            &operation,
            interactive,
            outcome,
            error,
            started.map_or(Duration::ZERO, |started| started.elapsed()),
            cx,
        );
        if succeeded && matches!(operation, Operation::Abort(_)) {
            self.pending_sequence = None;
        }
        // Every commit has a new ID: the undo entries name the old ones, and
        // the watcher still watches the git directory the conversion moved.
        if succeeded && matches!(operation, Operation::ConvertObjectFormat(_)) {
            self.undo_stack.clear();
            self.redo_stack.clear();
            if self.shown {
                self.watcher = self.start_watcher(cx).log_err();
            }
        }
        self.refresh(RefreshScope::ALL, cx);
        match result {
            Ok(OperationResult {
                outcome: OperationOutcome::StashPopConflicted,
                ..
            }) => {
                cx.emit(RepositoryEvent::Warning(
                    "Switched, but re-applying your changes caused conflicts. Your changes are kept in the stash list."
                        .into(),
                ));
            }
            Ok(OperationResult {
                outcome,
                head,
                squash_staged,
                pending_tokens,
                pending_passphrases,
                undo_entry,
            }) => {
                if !pending_tokens.is_empty() {
                    save_pending_tokens(pending_tokens, cx);
                }
                if !pending_passphrases.is_empty() {
                    save_pending_passphrases(pending_passphrases, cx);
                }
                let action = self.record_undo(&operation, undo_entry, cx);
                match outcome {
                    #[cfg(feature = "compose-commits-preview")]
                    OperationOutcome::Composed(outcome) => {
                        cx.emit(RepositoryEvent::Composed {
                            outcome: Arc::new(outcome),
                            action,
                        });
                    }
                    _ if !interactive => self.background_error = None,
                    _ => {
                        if let Some(message) = success_message(&operation, head, squash_staged) {
                            cx.emit(RepositoryEvent::OperationSucceeded {
                                message: message.into(),
                                action,
                            });
                        }
                    }
                }
            }
            Err(error) => {
                if matches!(operation, Operation::Undo(_) | Operation::Redo(_)) {
                    let mut released = std::mem::take(&mut self.undo_stack);
                    released.append(&mut self.redo_stack);
                    self.release_undo_entries(released, cx);
                }
                let kind = error.command_kind();
                match (kind, &operation) {
                    // A squash leaves no merge to continue: the conflicts are
                    // resolved in the index and committed like any change.
                    (
                        Some(CommandErrorKind::Conflict),
                        Operation::Merge {
                            mode: MergeMode::Squash,
                            ..
                        },
                    ) => cx.emit(RepositoryEvent::Warning(
                        "Resolve the conflicts, then commit the squash.".into(),
                    )),
                    (Some(CommandErrorKind::Conflict), _) => cx.emit(RepositoryEvent::Warning(
                        format!("{label} stopped with conflicts").into(),
                    )),
                    (Some(CommandErrorKind::WouldOverwrite), Operation::Switch(target)) => cx.emit(
                        RepositoryEvent::NeedsDecision(Decision::StashAndSwitch(target.clone())),
                    ),
                    (
                        Some(CommandErrorKind::NotFullyMerged),
                        Operation::DeleteBranch { name, .. },
                    ) => cx.emit(RepositoryEvent::NeedsDecision(Decision::ForceDeleteBranch(
                        name.clone(),
                    ))),
                    (_, Operation::RemoveWorktree { path, force: false }) if matches!(&error, GitError::Command(command) if command.stderr.contains("--force")) => {
                        cx.emit(RepositoryEvent::NeedsDecision(
                            Decision::ForceRemoveWorktree(path.clone()),
                        ))
                    }
                    _ => {
                        let (summary, details) = match &error {
                            GitError::Command(command) => {
                                (command.to_string(), command.stderr.clone())
                            }
                            other => (other.to_string(), other.to_string()),
                        };
                        let github_login = (kind == Some(CommandErrorKind::Authentication))
                            .then(|| {
                                let url = self.snapshot.as_ref()?.remote_url(remote.as_ref()?)?;
                                github::signed_in_login(
                                    AppServices::global(cx).active_profile(),
                                    url,
                                )
                            })
                            .flatten();
                        let error = OperationError {
                            kind,
                            summary,
                            details,
                            remote,
                            is_network: operation.is_network(),
                            github_login,
                            object_format: self
                                .snapshot
                                .as_ref()
                                .map(|snapshot| snapshot.object_format),
                        };
                        if interactive {
                            cx.emit(RepositoryEvent::OperationFailed { label, error });
                        } else {
                            let reason = if error.github_login.is_some() {
                                let profile = AppServices::global(cx).active_profile();
                                failure_message(&error, &profile.name)
                            } else {
                                error.summary.clone()
                            };
                            self.background_error =
                                Some(format!("Auto-fetch failed: {reason}").into());
                        }
                    }
                }
            }
        }
        cx.notify();
        if let Some(then) = self.after_operation.take() {
            then(self, succeeded, cx);
        }
    }

    /// Reports `repository_opened` once its first load finishes; a
    /// repository that was already open in a tab isn't reported again.
    pub fn set_open_source(&mut self, source: RepositorySource) {
        if !self.load_started {
            self.open_report = Some(OpenReport {
                source,
                started: None,
                snapshot_ms: None,
            });
        }
    }

    fn report_open(&mut self, cx: &mut Context<Self>) {
        let (Some(snapshot), Some(topology)) =
            (self.snapshot.clone(), self.history.topology.clone())
        else {
            return;
        };
        let Some(OpenReport {
            source,
            started: Some(started),
            snapshot_ms: Some(snapshot_ms),
        }) = self.open_report.take()
        else {
            return;
        };
        let history_ms = telemetry::duration_ms(started.elapsed()).saturating_sub(snapshot_ms);
        let status = &self.status;
        let changed_files = status.staged.len() + status.unstaged.len() + status.conflicted.len();
        let hosting = snapshot
            .remotes
            .iter()
            .find(|remote| remote.name == "origin")
            .or_else(|| snapshot.remotes.first())
            .map_or(Hosting::None, |remote| {
                Hosting::from_remote_url(&remote.url)
            });
        let mut event = RepositoryOpened {
            source,
            commits: Bucket::from_len(topology.oids.len()),
            local_branches: Bucket::from_len(snapshot.local_branches.len()),
            remote_branches: Bucket::from_len(snapshot.remote_branches.len()),
            tags: Bucket::from_len(snapshot.tags.len()),
            stashes: Bucket::from_len(snapshot.stashes.len()),
            changed_files: Bucket::from_len(changed_files),
            remotes: u32::try_from(snapshot.remotes.len()).unwrap_or(u32::MAX),
            hosting,
            lfs: false,
            submodules: u32::try_from(snapshot.submodules.len()).unwrap_or(u32::MAX),
            linked_worktree: snapshot
                .worktrees
                .iter()
                .any(|worktree| worktree.is_current && !worktree.is_main),
            snapshot_ms,
            history_ms,
        };
        let workdir = self.location.workdir.clone();
        let uses_lfs = cx.background_spawn(async move { ryft_git::uses_lfs(&workdir) });
        cx.spawn(async move |_, cx| {
            event.lfs = uses_lfs.await;
            cx.update(|cx| telemetry::record(cx, Event::RepositoryOpened(Box::new(event))));
        })
        .detach();
    }

    /// Updates the undo and redo stacks after `operation` succeeded and
    /// returns the button its notification offers.
    fn record_undo(
        &mut self,
        operation: &Operation,
        undo_entry: Option<UndoEntry>,
        cx: &mut Context<Self>,
    ) -> Option<SuccessAction> {
        match operation {
            Operation::Undo(entry) => {
                self.undo_stack.pop();
                if entry.can_redo() {
                    self.redo_stack.push(entry.clone());
                    Some(SuccessAction::Redo)
                } else {
                    let mut released = std::mem::take(&mut self.redo_stack);
                    released.push(entry.clone());
                    self.release_undo_entries(released, cx);
                    None
                }
            }
            Operation::Redo(entry) => {
                self.redo_stack.pop();
                self.undo_stack.push(entry.clone());
                Some(SuccessAction::Undo)
            }
            Operation::AddWorktree { path, .. } => Some(SuccessAction::Open(
                self.location
                    .workdir
                    .join(path)
                    .display()
                    .to_string()
                    .into(),
            )),
            _ => {
                self.undo_stack.push(undo_entry?);
                let excess = self.undo_stack.len().saturating_sub(MAX_UNDO_ENTRIES);
                let mut released: Vec<UndoEntry> = self.undo_stack.drain(..excess).collect();
                released.append(&mut self.redo_stack);
                self.release_undo_entries(released, cx);
                Some(SuccessAction::Undo)
            }
        }
    }

    /// Lets Git prune the objects of entries that left the undo and redo
    /// stacks.
    fn release_undo_entries(&self, entries: Vec<UndoEntry>, cx: &mut Context<Self>) {
        if entries.is_empty() {
            return;
        }
        let workdir = self.location.workdir.clone();
        cx.background_spawn(async move {
            ryft_git::release_undo_pins(&workdir, &entries).log_err();
        })
        .detach();
    }

    /// The remote whose credentials an operation needs: the explicit remote,
    /// else the upstream of HEAD, else `origin`, else the first remote.
    fn remote_for(&self, operation: &Operation) -> Option<String> {
        match operation {
            Operation::Push { remote, .. }
            | Operation::PushWithLease { remote, .. }
            | Operation::DeleteRemoteBranch { remote, .. }
            | Operation::FetchPullRequest { remote, .. }
            | Operation::PullFrom { remote, .. }
            | Operation::PushTag { remote, .. }
            | Operation::DeleteRemoteTag { remote, .. } => {
                return Some(remote.clone());
            }
            Operation::Fetch | Operation::Pull(_) => {}
            _ => return None,
        }
        let snapshot = self.snapshot.as_ref()?;
        if let Some(upstream) = snapshot.head_upstream() {
            return Some(upstream.remote.clone());
        }
        snapshot
            .remotes
            .iter()
            .find(|remote| remote.name == "origin")
            .or_else(|| snapshot.remotes.first())
            .map(|remote| remote.name.clone())
    }

    pub fn background_error(&self) -> Option<&SharedString> {
        self.background_error.as_ref()
    }

    /// Shows the repository's tab: watches it, and loads it or re-reads the
    /// refs and status that may have changed while it was hidden.
    pub fn show(&mut self, cx: &mut Context<Self>) {
        if self.shown {
            return;
        }
        self.shown = true;
        if self.watcher.is_none() {
            self.watcher = self.start_watcher(cx).log_err();
        }
        if self.auto_fetch_task.is_none() {
            self.auto_fetch_task = Some(Self::start_auto_fetch(cx));
        }
        // A first load still running reads the current state anyway.
        if !self.is_loading() {
            self.refresh(RefreshScope::ALL, cx);
        }
    }

    /// Hides the repository's tab and stops watching it, unless an operation
    /// runs in it, whose end refreshes it and stops the watcher.
    pub fn hide(&mut self) {
        self.shown = false;
        if self.operation.is_none() {
            self.watcher = None;
        }
    }

    /// Reads a hidden repository without watching it, so showing it later
    /// needs only a refresh.
    pub fn load_in_background(&mut self, cx: &mut Context<Self>) {
        if !self.load_started {
            self.refresh(RefreshScope::ALL, cx);
        }
    }

    pub fn load_started(&self) -> bool {
        self.load_started
    }

    /// Whether the first load finished: the first history batch is laid out,
    /// or reading the repository failed.
    pub fn is_loaded(&self) -> bool {
        self.load_error.is_some() || self.history.error.is_some() || self.history.topology.is_some()
    }

    /// Whether the first load started and hasn't finished.
    pub fn is_loading(&self) -> bool {
        self.load_started && !self.is_loaded()
    }

    #[cfg(test)]
    pub(crate) fn is_watching(&self) -> bool {
        self.watcher.is_some()
    }

    fn start_watcher(
        &self,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<(notify::RecommendedWatcher, Task<()>)> {
        let (sender, receiver) = smol::channel::unbounded::<RefreshScope>();
        let workdir = self.location.workdir.clone();
        let git_dir = self.location.git_dir.clone();
        // A linked worktree keeps its refs in the main repository's git dir.
        let common_dir = ryft_git::common_dir(&workdir)
            .log_err()
            .unwrap_or_else(|| git_dir.clone());
        let checker = IgnoreChecker::open(&workdir)?;
        let classify_workdir = workdir.clone();
        let classify_git_dir = git_dir.clone();
        let classify_common_dir = common_dir.clone();
        let mut watcher =
            notify::recommended_watcher(move |result: notify::Result<notify::Event>| {
                let event = match result {
                    Ok(event) => event,
                    Err(error) => {
                        tracing::debug!("watch error: {error}");
                        return;
                    }
                };
                let scope = event
                    .paths
                    .iter()
                    .map(|path| {
                        classify_change(
                            path,
                            &classify_workdir,
                            &classify_git_dir,
                            &classify_common_dir,
                            &checker,
                        )
                    })
                    .fold(RefreshScope::default(), RefreshScope::union);
                if (scope.refs || scope.status) && sender.try_send(scope).is_err() {
                    tracing::trace!("watcher receiver closed");
                }
            })?;
        watcher.watch(&workdir, notify::RecursiveMode::Recursive)?;
        if !common_dir.starts_with(&workdir) {
            watcher.watch(&common_dir, notify::RecursiveMode::Recursive)?;
        }
        if !git_dir.starts_with(&workdir) && !git_dir.starts_with(&common_dir) {
            watcher.watch(&git_dir, notify::RecursiveMode::Recursive)?;
        }
        let task = cx.spawn(async move |this, cx| {
            while let Ok(first) = receiver.recv().await {
                cx.background_executor().timer(WATCH_DEBOUNCE).await;
                let mut scope = first;
                while let Ok(more) = receiver.try_recv() {
                    scope = scope.union(more);
                }
                if this.update(cx, |this, cx| this.refresh(scope, cx)).is_err() {
                    return;
                }
            }
        });
        Ok((watcher, task))
    }
}

/// Whether a failed `operation` left a merge, rebase, cherry-pick or revert in
/// progress, so its undo capture waits for `Continue`.
fn sequence_paused(operation: &Operation, error: &GitError) -> bool {
    match operation {
        Operation::Continue(..) => true,
        // A conflicted squash makes no MERGE_HEAD, so nothing continues it.
        Operation::Merge {
            mode: MergeMode::Squash,
            ..
        } => false,
        Operation::Merge { .. }
        | Operation::Rebase { .. }
        | Operation::InteractiveRebase { .. }
        | Operation::CherryPick { .. }
        | Operation::Revert { .. }
        | Operation::Pull(_) => error.command_kind() == Some(CommandErrorKind::Conflict),
        _ => false,
    }
}

const REF_STATE_FILES: [&str; 7] = [
    "HEAD",
    "index",
    "packed-refs",
    "MERGE_HEAD",
    "REBASE_HEAD",
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
];

fn classify_change(
    path: &Path,
    workdir: &Path,
    git_dir: &Path,
    common_dir: &Path,
    checker: &IgnoreChecker,
) -> RefreshScope {
    if let Ok(relative) = path.strip_prefix(git_dir) {
        return classify_git_change(path, relative, true);
    }
    if let Ok(relative) = path.strip_prefix(common_dir) {
        return classify_git_change(path, relative, false);
    }
    match path.strip_prefix(workdir) {
        Ok(relative) if relative.as_os_str().is_empty() => RefreshScope::default(),
        Ok(relative) if checker.is_ignored(relative) => RefreshScope::default(),
        _ => RefreshScope {
            refs: false,
            status: true,
        },
    }
}

/// Classifies a change inside a git dir: this worktree's own (`own`), or
/// the common one shared by every worktree, whose refs and worktree list
/// matter but whose HEAD and index belong to another worktree.
fn classify_git_change(path: &Path, relative: &Path, own: bool) -> RefreshScope {
    let is_lock = path
        .extension()
        .is_some_and(|extension| extension == "lock");
    if is_lock || relative.starts_with("objects") || relative.starts_with("logs") {
        return RefreshScope::default();
    }
    let shared_state = relative.starts_with("refs")
        || relative == Path::new("packed-refs")
        || relative.starts_with("worktrees");
    let own_state = REF_STATE_FILES
        .iter()
        .any(|name| relative == Path::new(name))
        || relative.starts_with("rebase-merge")
        || relative.starts_with("rebase-apply");
    if shared_state || (own && own_state) {
        RefreshScope::ALL
    } else {
        RefreshScope::default()
    }
}

/// The notification after `operation` succeeded; `squash_staged` tells
/// whether a squash merge staged anything.
fn success_message(
    operation: &Operation,
    head: Option<Oid>,
    squash_staged: bool,
) -> Option<String> {
    match operation {
        Operation::ApplyPatch {
            kind: ryft_git::PatchKind::Discard,
            ..
        } => Some("Discarded lines".to_string()),
        Operation::FetchPullRequest { .. } | Operation::ApplyPatch { .. } => None,
        Operation::Undo(entry) => Some(format!("Undid {}", entry.label())),
        Operation::Redo(entry) => Some(format!("Redid {}", entry.label())),
        Operation::Discard { .. } => Some("Discarded changes".to_string()),
        Operation::CreateTag { name, .. } => Some(format!("Created tag {name}")),
        Operation::DeleteTag { name } => Some(format!("Deleted tag {name}")),
        Operation::PushTag { remote, name } => Some(format!("Pushed tag {name} to {remote}")),
        Operation::DeleteRemoteTag { remote, name } => {
            Some(format!("Deleted tag {name} from {remote}"))
        }
        Operation::Reset { mode, .. } => Some(match head {
            Some(head) => format!(
                "Reset ({}) to {}",
                mode.label().to_lowercase(),
                short_sha(head)
            ),
            None => format!("Reset ({})", mode.label().to_lowercase()),
        }),
        Operation::Stage(_)
        | Operation::StageAll
        | Operation::Unstage(_)
        | Operation::UnstageAll
        | Operation::MarkResolved(_)
        | Operation::TakeSide { .. } => None,
        Operation::Commit { amend, .. } => Some(match head {
            Some(head) if *amend => format!("Amended {}", short_sha(head)),
            Some(head) => format!("Committed {}", short_sha(head)),
            None => "Committed".to_string(),
        }),
        #[cfg(feature = "compose-commits-preview")]
        Operation::ComposeCommits(_) => None,
        Operation::CreateBranch { name, .. } => Some(format!("Created branch {name}")),
        Operation::Switch(target) | Operation::StashAndSwitch(target) => {
            Some(format!("Switched to {target}"))
        }
        Operation::RenameBranch { new, .. } => Some(format!("Renamed branch to {new}")),
        Operation::DeleteBranch { name, .. } => Some(format!("Deleted branch {name}")),
        Operation::DeleteRemoteBranch { remote, branch, .. } => {
            Some(format!("Deleted {remote}/{branch}"))
        }
        Operation::Fetch => Some("Fetched".to_string()),
        Operation::Pull(_)
        | Operation::PullFrom {
            allow_unrelated: false,
            ..
        } => Some("Pulled".to_string()),
        Operation::PullFrom {
            remote,
            branch,
            allow_unrelated: true,
            ..
        } => Some(format!("Combined with {remote}/{branch}")),
        Operation::ConvertObjectFormat(target) => Some(format!(
            "Converted to {}. Fetch to bring back the remote branches.",
            ryft_git::object_format_name(*target)
        )),
        Operation::Push {
            remote,
            local_branch,
            remote_branch,
            set_upstream,
            ..
        } => Some(if *set_upstream {
            format!("Published {local_branch} to {remote}/{remote_branch}")
        } else {
            format!("Pushed {local_branch} to {remote}/{remote_branch}")
        }),
        Operation::PushWithLease {
            remote,
            local_branch,
            remote_branch,
            ..
        } => Some(format!(
            "Force-pushed {local_branch} to {remote}/{remote_branch}"
        )),
        Operation::Merge {
            mode: MergeMode::Squash,
            ..
        } => Some(if squash_staged {
            "Changes staged. Commit to finish the squash.".to_string()
        } else {
            "Already up to date.".to_string()
        }),
        Operation::Merge { reference, .. } => {
            Some(format!("Merged {}", ryft_git::short_ref_name(reference)))
        }
        Operation::Rebase { onto } => Some(format!("Rebased onto {onto}")),
        Operation::InteractiveRebase { .. } => Some("Interactive rebase finished".to_string()),
        Operation::CherryPick { oids, .. } => Some(match oids.as_slice() {
            [oid] => format!("Cherry-picked {}", short_sha(*oid)),
            oids => format!("Cherry-picked {} commits", oids.len()),
        }),
        Operation::Revert { oid, .. } => Some(format!("Reverted {}", short_sha(*oid))),
        Operation::StashPush { .. } => Some("Stashed changes".to_string()),
        Operation::StashApply(index) => Some(format!("Applied stash@{{{index}}}")),
        Operation::StashPop(index) => Some(format!("Popped stash@{{{index}}}")),
        Operation::StashDrop { index, .. } => Some(format!("Dropped stash@{{{index}}}")),
        Operation::Continue(kind, _) => Some(format!("{} completed", kind.label())),
        Operation::Abort(kind) => Some(format!("{} aborted", kind.label())),
        Operation::Skip(_) => Some("Skipped commit".to_string()),
        Operation::SetLocalConfig(_) => Some("Applied profile to repository".to_string()),
        Operation::AddRemote { name, .. } => Some(format!("Added remote {name}")),
        Operation::SetRemoteUrl { name, .. } => Some(format!("Updated remote {name}")),
        Operation::RemoveRemote { name } => Some(format!("Removed remote {name}")),
        Operation::SubmoduleUpdate { .. } => Some("Updated submodules".to_string()),
        Operation::AddWorktree { path, .. } => {
            Some(format!("Created worktree at {}", path.display()))
        }
        Operation::RemoveWorktree { path, .. } => {
            Some(format!("Removed worktree {}", ryft_git::folder_name(path)))
        }
        Operation::PruneWorktrees => Some("Pruned missing worktrees".to_string()),
        Operation::LfsPull => Some("Pulled LFS files".to_string()),
        Operation::IgnorePath { pattern } => Some(format!("Added {pattern} to .gitignore")),
        Operation::RestoreFile { oid, path, .. } => {
            Some(format!("Restored {path} from {}", short_sha(*oid)))
        }
    }
}

pub fn workdir_path(location: &RepoLocation, relative: &str) -> PathBuf {
    location.workdir.join(relative)
}

pub fn short_sha(oid: Oid) -> String {
    let mut text = oid.to_string();
    text.truncate(7);
    text
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use gpui_kit::test::{TestAppContextExt as _, TestWindowExt as _};
    use ryft_git::test_support::TestRepo;

    use super::RefreshScope;
    use crate::{
        keyed_id,
        workspace::tests::{init_test_app, open_workspace},
    };

    #[gpui_kit::test]
    async fn a_status_refresh_keeps_the_branch_switch_of_the_refresh_it_replaces(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let config_dir = tempfile::tempdir().unwrap();
        cx.update(|cx| init_test_app(config_dir.path(), cx));
        let repo = TestRepo::new().unwrap();
        repo.write("a.txt", "one\n").unwrap();
        let head = repo.commit_all("First").unwrap();

        let (handle, workspace) = open_workspace(&repo, cx);
        let timeout = Duration::from_secs(30);
        cx.wait_for(handle, timeout, |window, _| {
            window
                .try_find(keyed_id("commit-row", head.to_string()))
                .is_some()
        })
        .await;
        let repository = cx.update(|cx| workspace.read(cx).repository().cloned().unwrap());
        // Without the watcher only the refreshes below read the repository.
        cx.update(|cx| repository.update(cx, |repository, _| repository.hide()));
        repo.git(&["switch", "-q", "-c", "topic"]).unwrap();
        repo.write("a.txt", "dirty\n").unwrap();
        // A switch ends with a full refresh, and the watcher's refresh for the
        // files it rewrote can start before that one lands.
        cx.update(|cx| {
            repository.update(cx, |repository, cx| {
                repository.refresh(RefreshScope::ALL, cx);
                repository.refresh(
                    RefreshScope {
                        refs: false,
                        status: true,
                    },
                    cx,
                );
            })
        });
        cx.wait_for(handle, timeout, |_, cx| {
            !repository.read(cx).status().is_clean()
        })
        .await;
        let branch = cx.update(|cx| {
            repository
                .read(cx)
                .snapshot()
                .and_then(|snapshot| snapshot.head_branch().map(str::to_string))
        });
        assert_eq!(branch.as_deref(), Some("topic"));
    }
}
