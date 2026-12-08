extern crate gpui_kit as gpui;

pub mod about;
pub mod account;
#[cfg(test)]
mod account_tests;
#[cfg(feature = "chatgpt-plan-preview")]
mod ai;
#[cfg(feature = "chatgpt-plan-preview")]
mod ai_pr;
#[cfg(feature = "chatgpt-plan-preview")]
mod ai_report;
#[cfg(feature = "chatgpt-plan-preview")]
mod ai_requests;
pub mod brand;
#[cfg(feature = "chatgpt-plan-preview")]
mod chatgpt_session;
#[cfg(feature = "chatgpt-plan-preview")]
mod chatgpt_settings;
pub mod cli;
pub mod cli_install;
pub mod cli_profile;
pub mod cli_requests;
#[cfg(feature = "compose-commits-preview")]
mod commit_composer;
pub mod conflict_view;
pub mod detail_panel;
pub mod dialogs;
pub mod diff_view;
pub mod external_tools;
pub mod file_view;
pub mod git_helpers;
pub mod github;
#[cfg(test)]
mod github_tests;
pub mod github_view;
pub mod graph_view;
pub mod onboarding;
pub mod profile;
pub mod rebase_editor;
pub mod repository;
pub mod repository_settings;
pub mod repository_switcher;
pub mod settings_window;
pub mod shortcuts;
pub mod sidebar;
pub mod sign_in;
pub mod signing;
pub mod signing_view;
pub mod telemetry;
pub mod theme;
pub mod ui;
pub mod updater;
pub mod whats_new;
pub mod workspace;

use std::{
    fmt::Display,
    path::{Path, PathBuf},
    process::ExitCode,
    sync::Arc,
};

use gpui_kit::{ElementId, SharedString};

gpui_kit::actions!(
    ryft,
    [
        OpenRepository,
        CloneRepository,
        InitRepository,
        CommandPalette,
        FocusSearch,
        Refresh,
        Fetch,
        Pull,
        Push,
        NewBranch,
        StashChanges,
        PopStash,
        StageAll,
        SwitchProfile,
        OpenSettings,
        RepositorySettings,
        ManageProfiles,
        SignInToGitHub,
        SwitchRepository,
        UndoLastCommit,
        ShowReflog,
        UndoOperation,
        RedoOperation,
        UpdateSubmodules,
        PruneWorktrees,
        ConvertRepository,
        CombineHistories,
        PullLfsFiles,
        ToggleSidebar,
        Quit,
        About,
        WhatsNew,
        CheckForUpdates,
        RestartToUpdate,
        ShowOnboarding,
        SignOutOfRyft,
        ShowShortcuts,
        HideRyft,
        HideOthers,
        ShowAll,
        Minimize,
        Zoom,
        ToggleFullScreen,
        OpenInTerminal,
        NewTab,
        CloseTab,
        NextTab,
        PreviousTab,
    ]
);

#[derive(Clone, PartialEq, Debug, gpui_kit::Action)]
#[action(namespace = ryft, no_json)]
pub struct CheckoutBranch {
    pub name: SharedString,
}

#[derive(Clone, PartialEq, Debug, gpui_kit::Action)]
#[action(namespace = ryft, no_json)]
pub struct SwitchToProfile {
    pub id: SharedString,
}

#[derive(Clone, PartialEq, Debug, gpui_kit::Action)]
#[action(namespace = ryft, no_json)]
pub struct CheckoutRemoteBranch {
    pub remote: SharedString,
    pub branch: SharedString,
}

#[derive(Clone, PartialEq, Debug, gpui_kit::Action)]
#[action(namespace = ryft, no_json)]
pub struct CheckoutCommit {
    pub oid: SharedString,
}

#[derive(Clone, PartialEq, Debug, gpui_kit::Action)]
#[action(namespace = ryft, no_json)]
pub struct NewBranchAt {
    pub reference: SharedString,
    pub label: SharedString,
}

#[derive(Clone, PartialEq, Debug, gpui_kit::Action)]
#[action(namespace = ryft, no_json)]
pub struct RenameBranchPrompt {
    pub name: SharedString,
}

#[derive(Clone, PartialEq, Debug, gpui_kit::Action)]
#[action(namespace = ryft, no_json)]
pub struct DeleteBranchPrompt {
    pub name: SharedString,
}

#[derive(Clone, PartialEq, Debug, gpui_kit::Action)]
#[action(namespace = ryft, no_json)]
pub struct DeleteRemoteBranchPrompt {
    pub remote: SharedString,
    pub branch: SharedString,
}

#[derive(Clone, PartialEq, Debug, gpui_kit::Action)]
#[action(namespace = ryft, no_json)]
pub struct CopyText {
    pub text: SharedString,
}

#[derive(Clone, PartialEq, Debug, gpui_kit::Action)]
#[action(namespace = ryft, no_json)]
pub struct PushBranch {
    pub name: SharedString,
}

/// Opens the force-push confirmation for the local branch `name`, or the
/// current branch when `None`.
#[derive(Clone, PartialEq, Debug, gpui_kit::Action)]
#[action(namespace = ryft, no_json)]
pub struct ForcePushBranch {
    pub name: Option<SharedString>,
}

/// Opens the tag dialog at `oid`, or at the selected commit (else HEAD) when empty.
#[derive(Clone, PartialEq, Debug, gpui_kit::Action)]
#[action(namespace = ryft, no_json)]
pub struct CreateTagAt {
    pub oid: SharedString,
}

#[derive(Clone, PartialEq, Debug, gpui_kit::Action)]
#[action(namespace = ryft, no_json)]
pub struct PushTag {
    pub name: SharedString,
}

#[derive(Clone, PartialEq, Debug, gpui_kit::Action)]
#[action(namespace = ryft, no_json)]
pub struct DeleteTagPrompt {
    pub name: SharedString,
}

#[derive(Clone, PartialEq, Debug, gpui_kit::Action)]
#[action(namespace = ryft, no_json)]
pub struct DeleteRemoteTagPrompt {
    pub name: SharedString,
}

#[derive(Clone, PartialEq, Debug, gpui_kit::Action)]
#[action(namespace = ryft, no_json)]
pub struct ResetTo {
    pub oid: SharedString,
    pub mode: ryft_git::ResetMode,
}

/// Opens the File History / Blame view for `path`.
#[derive(Clone, PartialEq, Debug, gpui_kit::Action)]
#[action(namespace = ryft, no_json)]
pub struct InspectFile {
    pub path: SharedString,
    pub blame: bool,
}

#[derive(Clone, PartialEq, Debug, gpui_kit::Action)]
#[action(namespace = ryft, no_json)]
pub struct OpenRecentRepository {
    pub path: SharedString,
}

/// Shows an absolute path in Finder or the platform's file manager.
#[derive(Clone, PartialEq, Debug, gpui_kit::Action)]
#[action(namespace = ryft, no_json)]
pub struct RevealPath {
    pub path: SharedString,
}

/// Initializes and updates the submodule at `path`, relative to the
/// repository.
#[derive(Clone, PartialEq, Debug, gpui_kit::Action)]
#[action(namespace = ryft, no_json)]
pub struct UpdateSubmodule {
    pub path: SharedString,
}

/// Opens the new-worktree dialog for `branch`, or for a new branch from HEAD
/// when empty.
#[derive(Clone, PartialEq, Debug, gpui_kit::Action)]
#[action(namespace = ryft, no_json)]
pub struct NewWorktree {
    pub branch: SharedString,
}

#[derive(Clone, PartialEq, Debug, gpui_kit::Action)]
#[action(namespace = ryft, no_json)]
pub struct RemoveWorktreePrompt {
    pub path: SharedString,
}

#[derive(Clone, PartialEq, Debug, gpui_kit::Action)]
#[action(namespace = ryft, no_json)]
pub struct OpenUrl {
    pub url: SharedString,
}

#[derive(Clone, PartialEq, Debug, gpui_kit::Action)]
#[action(namespace = ryft, no_json)]
pub struct CheckoutPullRequest {
    pub number: u64,
}

#[derive(Clone, PartialEq, Debug, gpui_kit::Action)]
#[action(namespace = ryft, no_json)]
pub struct CreateBranchForIssue {
    pub number: u64,
}

/// Opens the pull request dialog for `branch`, or the current branch when empty.
#[derive(Clone, PartialEq, Debug, gpui_kit::Action)]
#[action(namespace = ryft, no_json)]
pub struct CreatePullRequest {
    pub branch: SharedString,
}

#[derive(Clone, PartialEq, Debug, gpui_kit::Action)]
#[action(namespace = ryft, no_json)]
pub struct ControlWorkflowRun {
    pub id: u64,
    pub control: github::RunControl,
}

#[derive(Clone, PartialEq, Debug, gpui_kit::Action)]
#[action(namespace = ryft, no_json)]
pub struct PullWithMode {
    pub mode: ryft_config::PullMode,
}

/// Applies, pops or drops the stash at `index` (`stash@{index}`).
#[derive(Clone, PartialEq, Debug, gpui_kit::Action)]
#[action(namespace = ryft, no_json)]
pub struct StashAt {
    pub index: usize,
    pub kind: StashActionKind,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum StashActionKind {
    Apply,
    Pop,
    Drop,
}

#[derive(Clone, PartialEq, Debug, gpui_kit::Action)]
#[action(namespace = ryft, no_json)]
pub struct MergeBranch {
    pub name: SharedString,
}

#[derive(Clone, PartialEq, Debug, gpui_kit::Action)]
#[action(namespace = ryft, no_json)]
pub struct RebaseOntoBranch {
    pub name: SharedString,
}

#[derive(Clone, PartialEq, Debug, gpui_kit::Action)]
#[action(namespace = ryft, no_json)]
pub struct CherryPickCommit {
    pub oid: SharedString,
}

#[derive(Clone, PartialEq, Debug, gpui_kit::Action)]
#[action(namespace = ryft, no_json)]
pub struct RevertCommit {
    pub oid: SharedString,
}

#[derive(Clone, PartialEq, Debug, gpui_kit::Action)]
#[action(namespace = ryft, no_json)]
pub struct InteractiveRebaseFrom {
    pub oid: SharedString,
}

/// Compares HEAD with the commit `oid` points at.
#[derive(Clone, PartialEq, Debug, gpui_kit::Action)]
#[action(namespace = ryft, no_json)]
pub struct CompareWithHead {
    pub oid: SharedString,
}

/// Shows what HEAD added since it forked from the commit `base`, the tip of
/// a branch when the menu was opened.
#[derive(Clone, PartialEq, Debug, gpui_kit::Action)]
#[action(namespace = ryft, no_json)]
pub struct CompareBranchChanges {
    pub base: SharedString,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CommitEdit {
    Reword,
    Squash,
    Fixup,
    Drop,
}

/// Rewords, squashes or fixes up into its parent, or drops the commit `oid`.
#[derive(Clone, PartialEq, Debug, gpui_kit::Action)]
#[action(namespace = ryft, no_json)]
pub struct EditCommit {
    pub oid: SharedString,
    pub edit: CommitEdit,
}

/// Cherry-picks, squashes or reorders the commits selected in the graph,
/// listed newest first like the graph shows them.
#[derive(Clone, PartialEq, Debug, gpui_kit::Action)]
#[action(namespace = ryft, no_json)]
pub struct EditCommits {
    pub oids: Vec<SharedString>,
    pub edit: CommitsEdit,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CommitsEdit {
    CherryPick,
    Squash,
    Reorder,
}

/// A branch dragged onto the local branch `target`; `source_remote` marks a
/// remote-tracking branch such as `origin/main`.
#[derive(Clone, PartialEq, Debug, gpui_kit::Action)]
#[action(namespace = ryft, no_json)]
pub struct DropBranch {
    pub source: SharedString,
    pub source_remote: bool,
    pub target: SharedString,
}

pub trait ResultExt<T> {
    fn log_err(self) -> Option<T>;
}

impl<T, E: Display> ResultExt<T> for Result<T, E> {
    #[track_caller]
    fn log_err(self) -> Option<T> {
        match self {
            Ok(value) => Some(value),
            Err(error) => {
                let location = std::panic::Location::caller();
                tracing::error!("{}:{}: {error}", location.file(), location.line());
                ryft_telemetry::counters::count_error(location.file(), location.line());
                None
            }
        }
    }
}

/// Element id for a repeated element keyed by a domain value, such as
/// `("commit-row", oid)` or `("stage-file", path)`.
pub fn keyed_id(name: &'static str, key: impl Into<SharedString>) -> ElementId {
    ElementId::NamedChild(Arc::new(ElementId::from(name)), key.into())
}

/// Ryft's binary doubles as the `ryft` command line, git's askpass helper
/// and rebase editors; those modes must run before any GPUI initialization.
pub fn main_entry() -> ExitCode {
    let arguments: Vec<String> = std::env::args().collect();
    telemetry::PROCESS_START.get_or_init(std::time::Instant::now);
    match arguments.get(1).map(String::as_str) {
        Some("--ryft-sequence-editor") => {
            return match arguments.get(2) {
                Some(path) => git_helpers::run_sequence_editor(Path::new(path)),
                None => ExitCode::FAILURE,
            };
        }
        Some("--ryft-message-editor") => {
            return match arguments.get(2) {
                Some(path) => git_helpers::run_message_editor(Path::new(path)),
                None => ExitCode::FAILURE,
            };
        }
        _ => {}
    }
    if let Some(code) = cli::run(&arguments) {
        return code;
    }
    if std::env::var_os("RYFT_ASKPASS_SESSION").is_some() {
        return git_helpers::run_askpass_client(arguments.get(1..).unwrap_or_default().join(" "));
    }
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("RYFT_LOG")
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();
    let background = arguments
        .get(1)
        .is_some_and(|argument| argument == "--background");
    let path = arguments
        .get(1)
        .filter(|_| !background)
        .map(|path| std::fs::canonicalize(path).unwrap_or_else(|_| PathBuf::from(path)));
    // One Ryft at a time: a running one shows the path instead.
    if !background && cli::open_in_running_app(path.clone()) {
        return ExitCode::SUCCESS;
    }
    workspace::run_app(path, background);
    ExitCode::SUCCESS
}
