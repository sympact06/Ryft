use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, atomic::AtomicBool},
    time::Duration,
};

use gpui_kit::{AppContext as _, Context, EventEmitter, SharedString, Subscription, Task};
use notify::Watcher as _;
use ryft_git::{
    CommandErrorKind, CommitDetails, CommitSummary, CompareDetails, GitError, IgnoreChecker, Oid,
    Operation, OperationOutcome, PendingUndo, Progress, RepoLocation, RepoSnapshot, RunOptions,
    SequenceState, SwitchTarget, Topology, UndoEntry, WorkingTreeStatus, load_commit_details,
    load_commit_summaries, load_compare, load_snapshot, load_status, load_topology,
};
use ryft_graph::{GraphBuilder, GraphRow};

use crate::{
    ResultExt as _,
    git_helpers::{PendingPassphrase, PendingToken},
    github::{self, GitHubTokens},
    profile,
    signing::{self, SignatureState},
    workspace::{AppServices, failure_message, save_pending_passphrases, save_pending_tokens},
};

const WATCH_DEBOUNCE: Duration = Duration::from_millis(300);

pub const HISTORY_BATCH: usize = 2000;
pub const WIP_ID: u32 = u32::MAX;
const PREFETCH_ROWS: usize = 500;
const MAX_UNDO_ENTRIES: usize = 50;

/// Removes the undo pins an earlier session left, once: when the repository
/// opens, or before its first operation pins anything if that comes first.
type StaleUndoPins = Arc<LazyLock<(), Box<dyn FnOnce() + Send>>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Selection {
    Wip,
    Commit(Oid),
    Stash {
        index: usize,
        oid: Oid,
    },
    /// The changes from `base` to `target`.
    Compare {
        base: Oid,
        target: Oid,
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
    pub rows: Vec<GraphRow>,
    pub commits: Vec<CommitSummary>,
    builder: Option<GraphBuilder<u32>>,
    pub loaded: usize,
    pub has_wip: bool,
    pub head_row: Option<u32>,
    pub loading: bool,
    pub max_lane_count: u16,
    pub error: Option<SharedString>,
    generation: u64,
}

pub enum RowContent<'a> {
    Wip,
    Commit {
        row: u32,
        summary: &'a CommitSummary,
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
        self.commits.get(row).map(|summary| RowContent::Commit {
            row: row as u32,
            summary,
        })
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
        self.loaded < self.total_rows()
    }

    pub fn parent_count(&self, row: u32) -> usize {
        self.topology
            .as_ref()
            .and_then(|topology| topology.parents.get(row as usize))
            .map_or(0, |parents| parents.len())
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
    pub key: Option<(Oid, Oid)>,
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
    details_generation: u64,
    refresh_task: Task<()>,
    history_task: Task<()>,
    details_task: Task<()>,
    operation_task: Task<()>,
    after_operation: Option<AfterOperation>,
    watcher: Option<(notify::RecommendedWatcher, Task<()>)>,
    _auto_fetch_task: Task<()>,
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

type AfterOperation = Box<dyn FnOnce(&mut Repository, bool, &mut Context<Repository>)>;

pub struct RunningOperation {
    pub label: SharedString,
    pub progress: Option<Progress>,
    pub cancel: Arc<AtomicBool>,
    pub is_network: bool,
    pub interactive: bool,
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

struct Batch {
    rows: Vec<GraphRow>,
    commits: Vec<CommitSummary>,
    builder: GraphBuilder<u32>,
    loaded: usize,
}

fn load_batches(
    workdir: &Path,
    topology: &Topology,
    start: usize,
    end: usize,
    mut builder: GraphBuilder<u32>,
) -> Result<Batch, GitError> {
    let end = end.min(topology.oids.len());
    let mut rows = Vec::with_capacity(end.saturating_sub(start));
    for (row, parents) in topology.parents.iter().enumerate().take(end).skip(start) {
        rows.push(builder.push(row as u32, parents));
    }
    let commits = load_commit_summaries(workdir, &topology.oids[start..end])?;
    Ok(Batch {
        rows,
        commits,
        builder,
        loaded: end,
    })
}

impl Repository {
    pub fn new(location: RepoLocation, watch: bool, cx: &mut Context<Self>) -> Self {
        let signatures_digest = cx.try_global::<AppServices>().map_or(0, |services| {
            signing::signing_digest(&services.profiles.profiles, &services.signing_tools)
        });
        let subscriptions =
            vec![cx.observe_global::<AppServices>(|this, cx| this.signing_changed(cx))];
        let workdir = location.workdir.clone();
        let stale_undo_pins: StaleUndoPins = Arc::new(LazyLock::new(Box::new(move || {
            ryft_git::clear_undo_pins(&workdir).log_err();
        })));
        let cleanup = stale_undo_pins.clone();
        cx.background_spawn(async move {
            LazyLock::force(&cleanup);
        })
        .detach();
        let mut repository = Self {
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
            details_generation: 0,
            refresh_task: Task::ready(()),
            history_task: Task::ready(()),
            details_task: Task::ready(()),
            operation_task: Task::ready(()),
            after_operation: None,
            watcher: None,
            _auto_fetch_task: Task::ready(()),
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            stale_undo_pins,
            pending_sequence: None,
            signatures: HashMap::new(),
            signatures_digest,
            signature_task: Task::ready(()),
            _subscriptions: subscriptions,
        };
        if watch {
            repository.watcher = repository.start_watcher(cx).log_err();
            repository._auto_fetch_task = Self::start_auto_fetch(cx);
        }
        repository.refresh(RefreshScope::ALL, cx);
        repository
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
        let mut needs_history = false;
        match snapshot {
            Some(Ok(snapshot)) => {
                let changed = self
                    .snapshot
                    .as_ref()
                    .is_none_or(|previous| previous.refs_fingerprint != snapshot.refs_fingerprint);
                needs_history |= changed;
                // A sequence finished or aborted outside Ryft leaves nothing for
                // Continue to finish.
                if snapshot.state == SequenceState::Clean {
                    self.pending_sequence = None;
                }
                self.snapshot = Some(snapshot);
                self.load_error = None;
            }
            Some(Err(error)) => {
                self.load_error = Some(error.to_string().into());
            }
            None => {}
        }
        match status {
            Some(Ok(status)) => {
                let had_wip = !self.status.is_clean();
                needs_history |= had_wip == status.is_clean() && !first_load;
                self.status = status;
            }
            Some(Err(error)) => {
                self.load_error = Some(error.to_string().into());
            }
            None => {}
        }
        if self.snapshot.is_some()
            && (needs_history || first_load || self.history.topology.is_none())
        {
            self.reload_history(cx);
        }
        cx.notify();
    }

    pub fn reload_history(&mut self, cx: &mut Context<Self>) {
        let Some(snapshot) = self.snapshot.clone() else {
            return;
        };
        self.history.generation += 1;
        let generation = self.history.generation;
        self.history.loading = true;
        let workdir = self.location.workdir.clone();
        let include_remotes = cx
            .try_global::<AppServices>()
            .is_none_or(|services| services.settings.show_remote_branches);
        let has_wip = !self.status.is_clean();
        let head_oid = snapshot.head_oid();
        let task = cx.background_spawn(async move {
            let topology = Arc::new(load_topology(&workdir, include_remotes)?);
            let head_row = head_oid.and_then(|oid| topology.row_by_oid.get(&oid).copied());
            let mut builder = GraphBuilder::new();
            let wip_row = has_wip.then(|| match head_row {
                Some(head_row) => builder.push(WIP_ID, &[head_row]),
                None => builder.push(WIP_ID, &[]),
            });
            let batch = load_batches(&workdir, &topology, 0, HISTORY_BATCH, builder)?;
            Ok::<_, GitError>((topology, head_row, wip_row, batch))
        });
        self.history_task = cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                if this.history.generation != generation {
                    return;
                }
                let history = &mut this.history;
                history.loading = false;
                match result {
                    Ok((topology, head_row, wip_row, batch)) => {
                        history.rows = wip_row.into_iter().chain(batch.rows).collect();
                        history.max_lane_count = history
                            .rows
                            .iter()
                            .map(|row| row.lane_count)
                            .max()
                            .unwrap_or(0);
                        history.commits = batch.commits;
                        history.builder = Some(batch.builder);
                        history.loaded = batch.loaded;
                        history.has_wip = has_wip;
                        history.head_row = head_row;
                        // A rebase or reset can drop the selected commit from history.
                        let orphaned = matches!(
                            &this.selection,
                            Some(Selection::Commit(oid)) if !topology.row_by_oid.contains_key(oid)
                        );
                        history.topology = Some(topology);
                        history.error = None;
                        if this.selection.is_none() || orphaned {
                            let initial = if has_wip {
                                Some(Selection::Wip)
                            } else {
                                head_oid.map(Selection::Commit)
                            };
                            if let Some(selection) = initial {
                                this.select(selection, cx);
                            }
                        } else if this.selection == Some(Selection::Wip)
                            && !has_wip
                            && let Some(oid) = head_oid
                        {
                            this.select(Selection::Commit(oid), cx);
                        }
                    }
                    Err(error) => history.error = Some(error.to_string().into()),
                }
                cx.notify();
            })
            .log_err();
        });
        cx.notify();
    }

    /// Called while rendering the visible range; only starts work when needed.
    pub fn request_more_rows(&mut self, visible_end: usize, cx: &mut Context<Self>) {
        if self.history.loading
            || !self.history.has_more()
            || visible_end + PREFETCH_ROWS <= self.history.display_count()
        {
            return;
        }
        let target = self.history.loaded + HISTORY_BATCH;
        self.load_rows_until(target, cx);
    }

    /// Loads batches until `row` (a topology row) is laid out.
    pub fn ensure_rows_loaded(&mut self, row: usize, cx: &mut Context<Self>) {
        if row < self.history.loaded || self.history.loading {
            return;
        }
        let target = (row / HISTORY_BATCH + 1) * HISTORY_BATCH;
        self.load_rows_until(target, cx);
    }

    fn load_rows_until(&mut self, target: usize, cx: &mut Context<Self>) {
        let (Some(topology), Some(builder)) =
            (self.history.topology.clone(), self.history.builder.take())
        else {
            return;
        };
        self.history.loading = true;
        let generation = self.history.generation;
        let start = self.history.loaded;
        let workdir = self.location.workdir.clone();
        let task = cx.background_spawn(async move {
            load_batches(&workdir, &topology, start, target, builder)
        });
        self.history_task = cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                if this.history.generation != generation {
                    return;
                }
                let history = &mut this.history;
                history.loading = false;
                match result {
                    Ok(batch) => {
                        history.max_lane_count = batch
                            .rows
                            .iter()
                            .map(|row| row.lane_count)
                            .max()
                            .unwrap_or(0)
                            .max(history.max_lane_count);
                        history.rows.extend(batch.rows);
                        history.commits.extend(batch.commits);
                        history.builder = Some(batch.builder);
                        history.loaded = batch.loaded;
                    }
                    Err(error) => history.error = Some(error.to_string().into()),
                }
                cx.notify();
            })
            .log_err();
        });
    }

    pub fn select(&mut self, selection: Selection, cx: &mut Context<Self>) {
        if self.selection == Some(selection) {
            return;
        }
        self.selection = Some(selection);
        if let Selection::Compare { base, target } = selection {
            self.load_compare(base, target, cx);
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
            Some(Selection::Compare { base, target }) => self.load_compare(base, target, cx),
            selection => {
                if let Some(oid) = selection.and_then(|selection| selection.oid()) {
                    self.load_details(oid, cx);
                }
            }
        }
    }

    /// Shares `details_generation` with `load_details`, so whichever of the
    /// two was started last wins.
    fn load_compare(&mut self, base: Oid, target: Oid, cx: &mut Context<Self>) {
        self.details_generation += 1;
        let generation = self.details_generation;
        self.details = DetailsState::default();
        self.compare = CompareState {
            key: Some((base, target)),
            details: None,
            loading: true,
            error: None,
        };
        let workdir = self.location.workdir.clone();
        let task = cx.background_spawn(async move { load_compare(&workdir, base, target) });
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
            cx.emit(RepositoryEvent::OperationFailed {
                label,
                error: OperationError {
                    kind: None,
                    details: summary.clone(),
                    summary,
                    remote,
                    is_network: operation.is_network(),
                    github_login: None,
                },
            });
            return;
        };
        let profile = services.active_profile().clone();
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
                        | Operation::Skip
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
        self.operation = None;
        let OperationRun {
            result,
            pending_sequence,
        } = run;
        if pending_sequence.is_some() {
            self.pending_sequence = pending_sequence;
        }
        let succeeded = matches!(
            result,
            Ok(OperationResult {
                outcome: OperationOutcome::Done,
                ..
            })
        );
        if succeeded && matches!(operation, Operation::Abort(_)) {
            self.pending_sequence = None;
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
                outcome: OperationOutcome::Done,
                head,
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
                if !interactive {
                    self.background_error = None;
                } else if let Some(message) = success_message(&operation, head) {
                    cx.emit(RepositoryEvent::OperationSucceeded {
                        message: message.into(),
                        action,
                    });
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
            | Operation::DeleteRemoteBranch { remote, .. }
            | Operation::FetchPullRequest { remote, .. }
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

fn success_message(operation: &Operation, head: Option<Oid>) -> Option<String> {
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
        Operation::Pull(_) => Some("Pulled".to_string()),
        Operation::Push {
            remote,
            local_branch,
            remote_branch,
            set_upstream,
        } => Some(if *set_upstream {
            format!("Published {local_branch} to {remote}/{remote_branch}")
        } else {
            format!("Pushed {local_branch} to {remote}/{remote_branch}")
        }),
        Operation::Merge { reference } => Some(format!("Merged {reference}")),
        Operation::Rebase { onto } => Some(format!("Rebased onto {onto}")),
        Operation::InteractiveRebase { .. } => Some("Interactive rebase finished".to_string()),
        Operation::CherryPick { oid, .. } => Some(format!("Cherry-picked {}", short_sha(*oid))),
        Operation::Revert { oid, .. } => Some(format!("Reverted {}", short_sha(*oid))),
        Operation::StashPush { .. } => Some("Stashed changes".to_string()),
        Operation::StashApply(index) => Some(format!("Applied stash@{{{index}}}")),
        Operation::StashPop(index) => Some(format!("Popped stash@{{{index}}}")),
        Operation::StashDrop { index, .. } => Some(format!("Dropped stash@{{{index}}}")),
        Operation::Continue(kind, _) => Some(format!("{} completed", kind.label())),
        Operation::Abort(kind) => Some(format!("{} aborted", kind.label())),
        Operation::Skip => Some("Skipped commit".to_string()),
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
