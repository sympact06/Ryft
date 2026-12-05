use std::{
    cell::{Cell, RefCell},
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
};

use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, IndexPath, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariant, ButtonVariants as _},
    checkbox::Checkbox,
    dialog::{DialogAction, DialogClose, DialogFooter},
    h_flex,
    input::{Input, InputEvent, InputState, Textarea, TextareaState},
    label::Label,
    list::{List, ListDelegate, ListItem, ListState},
    popover::PopoverState,
    select::{Select, SelectState},
    v_flex,
};
use gpui_kit::{
    App, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement,
    ParentElement as _, PathPromptOptions, SharedString, Styled as _, Task, WeakEntity, Window,
    base::TestTextExt as _, div, prelude::FluentBuilder as _, px,
};
use ryft_config::SigningFormat;
use ryft_git::{
    HeadReflogEntry, MergeMode, Oid, Operation, RepoSnapshot, SequenceKind, SwitchTarget,
    branch_name_is_valid, tag_name_is_valid,
};

use crate::{
    ResultExt as _,
    git_helpers::{PromptKind, PromptReply, PromptRequest, matching_key},
    github,
    graph_view::relative_date,
    keyed_id,
    repository::{Repository, short_sha},
    workspace::{AppServices, Workspace},
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BranchChoice {
    NewBranch,
    Local {
        name: SharedString,
        is_head: bool,
    },
    Remote {
        remote: SharedString,
        branch: SharedString,
    },
}

impl BranchChoice {
    fn label(&self) -> SharedString {
        match self {
            BranchChoice::NewBranch => "New Branch…".into(),
            BranchChoice::Local { name, .. } => name.clone(),
            BranchChoice::Remote { remote, branch } => format!("{remote}/{branch}").into(),
        }
    }
}

/// Searchable list of local then remote branches shown from the titlebar.
pub struct BranchPicker {
    workspace: WeakEntity<Workspace>,
    choices: Vec<BranchChoice>,
    matches: Vec<usize>,
    query: String,
    selected: Option<usize>,
    pub popover: Option<WeakEntity<PopoverState>>,
}

impl BranchPicker {
    pub fn new(workspace: WeakEntity<Workspace>) -> Self {
        Self {
            workspace,
            choices: vec![BranchChoice::NewBranch],
            matches: vec![0],
            query: String::new(),
            selected: None,
            popover: None,
        }
    }

    pub fn set_snapshot(&mut self, snapshot: &RepoSnapshot) {
        let mut choices = vec![BranchChoice::NewBranch];
        choices.extend(
            snapshot
                .local_branches
                .iter()
                .map(|branch| BranchChoice::Local {
                    name: branch.name.clone().into(),
                    is_head: branch.is_head,
                }),
        );
        choices.extend(
            snapshot
                .remote_branches
                .iter()
                .map(|branch| BranchChoice::Remote {
                    remote: branch.remote.clone().into(),
                    branch: branch.name.clone().into(),
                }),
        );
        self.choices = choices;
        self.apply_query();
    }

    fn apply_query(&mut self) {
        let query = self.query.to_lowercase();
        self.matches = self
            .choices
            .iter()
            .enumerate()
            .filter(|(_, choice)| {
                query.is_empty()
                    || matches!(choice, BranchChoice::NewBranch)
                    || choice.label().to_lowercase().contains(&query)
            })
            .map(|(ix, _)| ix)
            .collect();
        self.selected = self
            .selected
            .filter(|selected| *selected < self.matches.len());
    }
}

impl ListDelegate for BranchPicker {
    type Item = ListItem;

    fn perform_search(
        &mut self,
        query: &str,
        _: &mut Window,
        cx: &mut Context<ListState<Self>>,
    ) -> Task<()> {
        self.query = query.trim().to_string();
        self.apply_query();
        cx.notify();
        Task::ready(())
    }

    fn items_count(&self, _: usize, _: &App) -> usize {
        self.matches.len()
    }

    fn render_item(
        &mut self,
        ix: IndexPath,
        _: &mut Window,
        cx: &mut Context<ListState<Self>>,
    ) -> Option<Self::Item> {
        let choice = self.choices.get(*self.matches.get(ix.row)?)?;
        let (icon, is_head) = match choice {
            BranchChoice::NewBranch => (gpui_kit::assets::IconName::GitBranchPlus, false),
            BranchChoice::Local { is_head, .. } => {
                (gpui_kit::assets::IconName::GitBranch, *is_head)
            }
            BranchChoice::Remote { .. } => (gpui_kit::assets::IconName::Cloud, false),
        };
        Some(
            ListItem::new(keyed_id("branch-choice", choice.label()))
                .selected(self.selected == Some(ix.row))
                .child(
                    h_flex()
                        .gap_2()
                        .text_sm()
                        .child(
                            Icon::new(icon)
                                .small()
                                .text_color(cx.theme().muted_foreground),
                        )
                        .child(div().flex_1().truncate().child(choice.label()))
                        .when(is_head, |this| {
                            this.child(
                                Icon::new(IconName::Check)
                                    .xsmall()
                                    .text_color(cx.theme().primary),
                            )
                        }),
                ),
        )
    }

    fn set_selected_index(
        &mut self,
        ix: Option<IndexPath>,
        _: &mut Window,
        cx: &mut Context<ListState<Self>>,
    ) {
        self.selected = ix.map(|ix| ix.row);
        cx.notify();
    }

    fn confirm(&mut self, _: bool, window: &mut Window, cx: &mut Context<ListState<Self>>) {
        let Some(choice) = self
            .selected
            .and_then(|selected| self.matches.get(selected))
            .and_then(|ix| self.choices.get(*ix))
            .cloned()
        else {
            return;
        };
        if let Some(popover) = self.popover.as_ref().and_then(WeakEntity::upgrade) {
            popover.update(cx, |popover, cx| popover.dismiss(window, cx));
        }
        self.workspace
            .update(cx, |workspace, cx| {
                workspace.choose_branch(choice, window, cx)
            })
            .log_err();
    }
}

fn local_branch_names(repository: &Entity<Repository>, cx: &App) -> Vec<String> {
    repository
        .read(cx)
        .snapshot()
        .map(|snapshot| {
            snapshot
                .local_branches
                .iter()
                .map(|branch| branch.name.clone())
                .collect()
        })
        .unwrap_or_default()
}

/// Returns the reason a branch name can't be used, if any.
fn branch_name_error(name: &str, existing: &[String], unchanged: Option<&str>) -> Option<String> {
    let name = name.trim();
    if name.is_empty() || Some(name) == unchanged {
        return None;
    }
    if !branch_name_is_valid(name) {
        return Some("Invalid branch name".to_string());
    }
    existing
        .iter()
        .any(|branch| branch == name)
        .then(|| format!("A branch named {name} already exists"))
}

pub(crate) fn dialog_buttons(ok_label: &'static str) -> DialogFooter {
    DialogFooter::new()
        .child(DialogClose::new().child(Button::new("dialog-cancel").outline().label("Cancel")))
        .child(DialogAction::new().child(Button::new("dialog-ok").primary().label(ok_label)))
}

pub(crate) fn focus_once(
    focused: &Rc<Cell<bool>>,
    input: &Entity<InputState>,
    window: &mut Window,
    cx: &mut App,
) {
    if !focused.replace(true) {
        input.update(cx, |input, cx| input.focus(window, cx));
    }
}

pub struct BranchStart {
    pub reference: String,
    pub label: SharedString,
}

/// Asks for the name of a branch to create at `start` (HEAD when `None`).
/// With `allow_checkout` the dialog offers to check it out, on by default;
/// without it the branch is only created.
pub fn open_new_branch(
    repository: Entity<Repository>,
    start: Option<BranchStart>,
    initial_name: Option<String>,
    allow_checkout: bool,
    window: &mut Window,
    cx: &mut App,
) {
    let name = cx.new(|cx| {
        InputState::new(window, cx)
            .placeholder("Branch name")
            .default_value(initial_name.unwrap_or_default())
    });
    let checkout = cx.new(|_| allow_checkout);
    let focused = Rc::new(Cell::new(false));
    let start = Rc::new(start.unwrap_or(BranchStart {
        reference: "HEAD".to_string(),
        label: "HEAD".into(),
    }));
    window.open_dialog(cx, move |dialog, window, cx| {
        focus_once(&focused, &name, window, cx);
        let existing = local_branch_names(&repository, cx);
        let value = name.read(cx).value();
        let error = branch_name_error(&value, &existing, None);
        let checked = *checkout.read(cx);
        let repository = repository.clone();
        let ok_name = name.clone();
        let ok_checkout = checkout.clone();
        let ok_start = start.clone();
        let toggle = checkout.clone();
        dialog
            .title("New Branch")
            .w(px(440.))
            .child(
                v_flex()
                    .gap_3()
                    .child(Input::new(&name).id("new-branch-name"))
                    .when_some(error, |this, error| {
                        this.child(div().text_xs().text_color(cx.theme().danger).child(error))
                    })
                    .child(
                        div()
                            .text_sm()
                            .text_color(cx.theme().muted_foreground)
                            .child(format!("Starts at {}", start.label)),
                    )
                    .when(allow_checkout, |this| {
                        this.child(
                            Checkbox::new("new-branch-checkout")
                                .label("Check out after creating")
                                .checked(checked)
                                .on_change(move |checked: &bool, _, cx| {
                                    let checked = *checked;
                                    toggle.update(cx, |value, cx| {
                                        *value = checked;
                                        cx.notify();
                                    });
                                }),
                        )
                    }),
            )
            .footer(dialog_buttons("Create Branch"))
            .on_ok(move |_, _, cx| {
                let name = ok_name.read(cx).value().trim().to_string();
                let existing = local_branch_names(&repository, cx);
                if name.is_empty() || branch_name_error(&name, &existing, None).is_some() {
                    return false;
                }
                let operation = Operation::CreateBranch {
                    name,
                    start: ok_start.reference.clone(),
                    checkout: allow_checkout && *ok_checkout.read(cx),
                };
                repository.update(cx, |repository, cx| repository.run(operation, cx));
                true
            })
    });
}

fn reflog_selector(entry: &HeadReflogEntry) -> String {
    format!("HEAD@{{{}}}", entry.index)
}

/// The searchable HEAD reflog of one worktree. Picking an entry asks for
/// the name of a branch to create at its commit, without checking it out.
pub struct ReflogPicker {
    repository: Entity<Repository>,
    entries: Arc<Vec<HeadReflogEntry>>,
    matches: Vec<usize>,
    query: String,
    selected: Option<usize>,
}

impl ReflogPicker {
    fn apply_query(&mut self) {
        let query = self.query.to_lowercase();
        self.matches = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| {
                query.is_empty()
                    || reflog_selector(entry).to_lowercase().contains(&query)
                    || entry.message.to_lowercase().contains(&query)
                    || entry.oid.to_string().starts_with(&query)
            })
            .map(|(ix, _)| ix)
            .collect();
        self.selected = self
            .selected
            .filter(|selected| *selected < self.matches.len());
    }
}

impl ListDelegate for ReflogPicker {
    type Item = ListItem;

    fn perform_search(
        &mut self,
        query: &str,
        _: &mut Window,
        cx: &mut Context<ListState<Self>>,
    ) -> Task<()> {
        self.query = query.trim().to_string();
        self.apply_query();
        cx.notify();
        Task::ready(())
    }

    fn items_count(&self, _: usize, _: &App) -> usize {
        self.matches.len()
    }

    fn render_item(
        &mut self,
        ix: IndexPath,
        _: &mut Window,
        cx: &mut Context<ListState<Self>>,
    ) -> Option<Self::Item> {
        let entry = self.entries.get(*self.matches.get(ix.row)?)?;
        let muted = cx.theme().muted_foreground;
        let mono = cx.theme().mono_font_family.clone();
        Some(
            ListItem::new(keyed_id("reflog-entry", entry.index.to_string()))
                .selected(self.selected == Some(ix.row))
                .child(
                    h_flex()
                        .w_full()
                        .gap_3()
                        .text_sm()
                        .child(
                            div()
                                .w(px(84.))
                                .flex_none()
                                .font_family(mono.clone())
                                .child(reflog_selector(entry)),
                        )
                        .child(
                            div()
                                .flex_none()
                                .font_family(mono)
                                .text_xs()
                                .text_color(muted)
                                .child(short_sha(entry.oid)),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .child(Label::new(entry.message.clone())),
                        )
                        .child(
                            div()
                                .flex_none()
                                .text_color(muted)
                                .child(relative_date(entry.time)),
                        ),
                ),
        )
    }

    fn render_empty(
        &mut self,
        _: &mut Window,
        cx: &mut Context<ListState<Self>>,
    ) -> impl IntoElement {
        let message = if self.entries.is_empty() {
            "No HEAD reflog entries in this worktree."
        } else {
            "No reflog entries match."
        };
        h_flex()
            .size_full()
            .justify_center()
            .text_sm()
            .text_color(cx.theme().muted_foreground)
            .child(Label::new(message))
    }

    fn set_selected_index(
        &mut self,
        ix: Option<IndexPath>,
        _: &mut Window,
        cx: &mut Context<ListState<Self>>,
    ) {
        self.selected = ix.map(|ix| ix.row);
        cx.notify();
    }

    fn confirm(&mut self, _: bool, window: &mut Window, cx: &mut Context<ListState<Self>>) {
        let Some(entry) = self
            .selected
            .and_then(|selected| self.matches.get(selected))
            .and_then(|ix| self.entries.get(*ix))
        else {
            return;
        };
        // The full id, never the selector: `HEAD@{n}` names another commit
        // as soon as HEAD moves again.
        let start = BranchStart {
            reference: entry.oid.to_string(),
            label: format!("{} ({})", reflog_selector(entry), short_sha(entry.oid)).into(),
        };
        let repository = self.repository.clone();
        window.close_dialog(cx);
        open_new_branch(repository, Some(start), None, false, window, cx);
    }
}

/// Lists `entries`, the HEAD reflog of `repository`'s worktree, to create a
/// branch at one of their commits.
pub fn open_reflog(
    repository: Entity<Repository>,
    entries: Vec<HeadReflogEntry>,
    window: &mut Window,
    cx: &mut App,
) {
    let mut picker = ReflogPicker {
        repository,
        entries: Arc::new(entries),
        matches: Vec::new(),
        query: String::new(),
        selected: None,
    };
    picker.apply_query();
    let state = cx.new(|cx| ListState::new(picker, window, cx).searchable(true));
    let focused = Rc::new(Cell::new(false));
    window.open_dialog(cx, move |dialog, window, cx| {
        if !focused.replace(true) {
            state.update(cx, |state, cx| state.focus(window, cx));
        }
        dialog.title("Recover from Reflog").w(px(640.)).child(
            v_flex()
                .gap_3()
                .child(
                    div()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child(
                            "Pick where HEAD was to create a branch there. Nothing is checked out.",
                        ),
                )
                .child(
                    div()
                        .h(px(360.))
                        .border_1()
                        .border_color(cx.theme().border)
                        .rounded(cx.theme().radius)
                        .child(List::new(&state).size_full()),
                ),
        )
    });
}

fn tag_name_error(name: &str, existing: &[String]) -> Option<String> {
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    if !tag_name_is_valid(name) {
        return Some("Invalid tag name".to_string());
    }
    existing
        .iter()
        .any(|tag| tag == name)
        .then(|| format!("A tag named {name} already exists"))
}

/// Creates a lightweight tag, or an annotated one when a message is given,
/// optionally pushing it to `push_remote` afterwards.
pub fn open_create_tag(
    repository: Entity<Repository>,
    start: BranchStart,
    push_remote: Option<String>,
    window: &mut Window,
    cx: &mut App,
) {
    let name = cx.new(|cx| InputState::new(window, cx).placeholder("v1.0.0"));
    let message = cx.new(|cx| {
        TextareaState::new(window, cx)
            .auto_grow(3, 8)
            .placeholder("Message (optional; makes an annotated tag)")
    });
    let push = cx.new(|_| false);
    let focused = Rc::new(Cell::new(false));
    let start = Rc::new(start);
    let signing = AppServices::global(cx)
        .active_profile()
        .signing
        .clone()
        .filter(|signing| signing.has_key() && signing.sign_tags);
    let sign = signing.is_some();
    let signing_note = match signing.map(|signing| signing.format) {
        Some(SigningFormat::OpenPgp) => "Annotated tags are signed with your OpenPGP key",
        _ => "Annotated tags are signed with your SSH key",
    };
    window.open_dialog(cx, move |dialog, window, cx| {
        focus_once(&focused, &name, window, cx);
        let existing = tag_names(&repository, cx);
        let error = tag_name_error(&name.read(cx).value(), &existing);
        let push_checked = *push.read(cx);
        let toggle = push.clone();
        let repository = repository.clone();
        let ok_name = name.clone();
        let ok_message = message.clone();
        let ok_push = push.clone();
        let ok_start = start.clone();
        let ok_remote = push_remote.clone();
        dialog
            .title("Create Tag")
            .w(px(460.))
            .child(
                v_flex()
                    .gap_3()
                    .child(Input::new(&name).id("tag-name"))
                    .when_some(error, |this, error| {
                        this.child(div().text_xs().text_color(cx.theme().danger).child(error))
                    })
                    .child(
                        div()
                            .text_sm()
                            .text_color(cx.theme().muted_foreground)
                            .child(format!("Points at {}", start.label)),
                    )
                    .child(Textarea::new(&message))
                    .when(sign, |this| {
                        this.child(
                            div()
                                .id("tag-signing-note")
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(signing_note),
                        )
                    })
                    .when_some(push_remote.clone(), |this, remote| {
                        this.child(
                            Checkbox::new("tag-push")
                                .label(format!("Push to {remote} after creating"))
                                .checked(push_checked)
                                .on_change(move |checked: &bool, _, cx| {
                                    let checked = *checked;
                                    toggle.update(cx, |value, cx| {
                                        *value = checked;
                                        cx.notify();
                                    });
                                }),
                        )
                    }),
            )
            .footer(dialog_buttons("Create Tag"))
            .on_ok(move |_, _, cx| {
                let name = ok_name.read(cx).value().trim().to_string();
                let existing = tag_names(&repository, cx);
                if name.is_empty() || tag_name_error(&name, &existing).is_some() {
                    return false;
                }
                let message = ok_message.read(cx).value().trim().to_string();
                let operation = Operation::CreateTag {
                    name: name.clone(),
                    target: ok_start.reference.clone(),
                    message: (!message.is_empty()).then_some(message),
                    sign,
                };
                let push_to = ok_remote.clone().filter(|_| *ok_push.read(cx));
                repository.update(cx, |repository, cx| match push_to {
                    Some(remote) => {
                        repository.run_then(operation, cx, move |repository, ok, cx| {
                            if ok {
                                repository.run(Operation::PushTag { remote, name }, cx);
                            }
                        })
                    }
                    None => repository.run(operation, cx),
                });
                true
            })
    });
}

fn tag_names(repository: &Entity<Repository>, cx: &App) -> Vec<String> {
    repository
        .read(cx)
        .snapshot()
        .map(|snapshot| snapshot.tags.iter().map(|tag| tag.name.clone()).collect())
        .unwrap_or_default()
}

pub fn open_rename_branch(
    repository: Entity<Repository>,
    old: String,
    window: &mut Window,
    cx: &mut App,
) {
    let name = cx.new(|cx| InputState::new(window, cx).default_value(old.clone()));
    let focused = Rc::new(Cell::new(false));
    window.open_dialog(cx, move |dialog, window, cx| {
        focus_once(&focused, &name, window, cx);
        let existing = local_branch_names(&repository, cx);
        let value = name.read(cx).value();
        let error = branch_name_error(&value, &existing, Some(&old));
        let repository = repository.clone();
        let ok_name = name.clone();
        let ok_old = old.clone();
        dialog
            .title(format!("Rename {old}"))
            .w(px(440.))
            .child(
                v_flex()
                    .gap_3()
                    .child(Input::new(&name).id("rename-branch-name"))
                    .when_some(error, |this, error| {
                        this.child(div().text_xs().text_color(cx.theme().danger).child(error))
                    }),
            )
            .footer(dialog_buttons("Rename"))
            .on_ok(move |_, _, cx| {
                let new = ok_name.read(cx).value().trim().to_string();
                let existing = local_branch_names(&repository, cx);
                if new.is_empty() || branch_name_error(&new, &existing, Some(&ok_old)).is_some() {
                    return false;
                }
                if new != ok_old {
                    let operation = Operation::RenameBranch {
                        old: ok_old.clone(),
                        new,
                    };
                    repository.update(cx, |repository, cx| repository.run(operation, cx));
                }
                true
            })
    });
}

/// Why a worktree for `branch` in `folder` can't be created, if anything.
fn worktree_error(
    repository: &Entity<Repository>,
    branch: &str,
    folder: &str,
    cx: &App,
) -> Option<String> {
    let branch = branch.trim();
    if branch.is_empty() {
        return None;
    }
    if let Some(error) = branch_name_error(branch, &[], None) {
        return Some(error);
    }
    let repository = repository.read(cx);
    if let Some(snapshot) = repository.snapshot() {
        // Without linked worktrees the list is empty; the open one is the main.
        let checked_out = snapshot
            .worktrees
            .iter()
            .find(|worktree| worktree.branch.as_deref() == Some(branch))
            .map(|worktree| worktree.path.clone())
            .or_else(|| {
                (snapshot.worktrees.is_empty() && snapshot.head_branch() == Some(branch))
                    .then(|| repository.workdir().to_path_buf())
            });
        if let Some(path) = checked_out {
            return Some(format!(
                "{branch} is already checked out in {}",
                path.display()
            ));
        }
    }
    let folder = folder.trim();
    let occupied = !folder.is_empty()
        && match std::fs::read_dir(repository.workdir().join(folder)) {
            Ok(mut entries) => entries.next().is_some(),
            Err(error) => error.kind() != std::io::ErrorKind::NotFound,
        };
    occupied.then(|| format!("{folder} already exists"))
}

/// The new-worktree dialog's folder field, which follows the branch name
/// inside `parent` until the user edits it.
#[derive(Clone)]
struct WorktreeFolder {
    input: Entity<InputState>,
    parent: Rc<RefCell<PathBuf>>,
    main_name: Rc<str>,
    edited: Rc<Cell<bool>>,
}

impl WorktreeFolder {
    fn derive(&self, branch: &str) -> String {
        let branch = branch.trim();
        if branch.is_empty() {
            return String::new();
        }
        self.parent
            .borrow()
            .join(format!("{}-{}", self.main_name, branch.replace('/', "-")))
            .display()
            .to_string()
    }

    fn follow_branch(&self, branch: &str, window: &mut Window, cx: &mut App) {
        if !self.edited.get() {
            let derived = self.derive(branch);
            self.input
                .update(cx, |input, cx| input.set_value(derived, window, cx));
        }
    }

    /// Moves the folder into a chosen parent folder, keeping its name.
    fn browse(&self, branch: Entity<InputState>, window: &mut Window, cx: &mut App) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Choose".into()),
        });
        let folder = self.clone();
        window
            .spawn(cx, async move |cx| {
                let Ok(Ok(Some(paths))) = paths.await else {
                    return;
                };
                let Some(chosen) = paths.into_iter().next() else {
                    return;
                };
                cx.update(|window, cx| {
                    let name =
                        ryft_git::folder_name(Path::new(folder.input.read(cx).value().as_ref()));
                    let value = chosen.join(name).display().to_string();
                    *folder.parent.borrow_mut() = chosen;
                    if folder.edited.get() {
                        folder
                            .input
                            .update(cx, |input, cx| input.set_value(value, window, cx));
                    } else {
                        folder.follow_branch(&branch.read(cx).value(), window, cx);
                    }
                })
                .log_err();
            })
            .detach();
    }
}

/// Creates a linked worktree checking out `branch`, which is created from
/// HEAD when no local branch has that name.
pub fn open_new_worktree(
    repository: Entity<Repository>,
    branch: SharedString,
    window: &mut Window,
    cx: &mut App,
) {
    let main = {
        let repository = repository.read(cx);
        repository
            .snapshot()
            .and_then(|snapshot| {
                snapshot
                    .worktrees
                    .iter()
                    .find(|worktree| worktree.is_main)
                    .map(|worktree| worktree.path.clone())
            })
            .unwrap_or_else(|| repository.workdir().to_path_buf())
    };
    let branch_input = cx.new(|cx| {
        InputState::new(window, cx)
            .placeholder("Branch name")
            .default_value(branch.to_string())
    });
    let folder = WorktreeFolder {
        input: cx.new(|cx| InputState::new(window, cx).placeholder("Folder")),
        parent: Rc::new(RefCell::new(
            main.parent().map_or_else(|| main.clone(), PathBuf::from),
        )),
        main_name: ryft_git::folder_name(&main).into(),
        edited: Rc::new(Cell::new(false)),
    };
    folder.follow_branch(&branch, window, cx);
    let following = folder.clone();
    window
        .subscribe(
            &branch_input,
            cx,
            move |branch, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::Change) {
                    following.follow_branch(&branch.read(cx).value(), window, cx);
                }
            },
        )
        .detach();
    let edited = folder.edited.clone();
    window
        .subscribe(&folder.input, cx, move |_, event: &InputEvent, _, _| {
            if matches!(event, InputEvent::Change) {
                edited.set(true);
            }
        })
        .detach();
    let focused = Rc::new(Cell::new(false));
    window.open_dialog(cx, move |dialog, window, cx| {
        focus_once(&focused, &branch_input, window, cx);
        let error = worktree_error(
            &repository,
            &branch_input.read(cx).value(),
            &folder.input.read(cx).value(),
            cx,
        );
        let browse = folder.clone();
        let browse_branch = branch_input.clone();
        let repository = repository.clone();
        let ok_branch = branch_input.clone();
        let ok_folder = folder.input.clone();
        dialog
            .title("New Worktree")
            .w(px(520.))
            .child(
                v_flex()
                    .gap_3()
                    .child(
                        v_flex()
                            .gap_1()
                            .child(div().text_xs().child("Branch"))
                            .child(Input::new(&branch_input).id("new-worktree-branch")),
                    )
                    .child(
                        v_flex()
                            .gap_1()
                            .child(div().text_xs().child("Folder"))
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(
                                        div().flex_1().min_w_0().child(
                                            Input::new(&folder.input).id("new-worktree-folder"),
                                        ),
                                    )
                                    .child(
                                        Button::new("new-worktree-browse")
                                            .outline()
                                            .small()
                                            .label("Browse…")
                                            .on_click(move |_, window, cx| {
                                                browse.browse(browse_branch.clone(), window, cx)
                                            }),
                                    ),
                            ),
                    )
                    .when_some(error, |this, error| {
                        this.child(div().text_xs().text_color(cx.theme().danger).child(error))
                    }),
            )
            .footer(dialog_buttons("Create Worktree"))
            .on_ok(move |_, _, cx| {
                let branch = ok_branch.read(cx).value().trim().to_string();
                let folder = ok_folder.read(cx).value().trim().to_string();
                if branch.is_empty()
                    || folder.is_empty()
                    || worktree_error(&repository, &branch, &folder, cx).is_some()
                {
                    return false;
                }
                let create_branch = !local_branch_names(&repository, cx).contains(&branch);
                let path = repository.read(cx).workdir().join(folder);
                let operation = Operation::AddWorktree {
                    path,
                    branch,
                    create_branch,
                };
                repository.update(cx, |repository, cx| repository.run(operation, cx));
                true
            })
    });
}

#[derive(Clone)]
pub struct Confirmation {
    pub title: String,
    pub description: Option<String>,
    pub ok_label: &'static str,
    pub danger: bool,
}

impl Confirmation {
    pub fn new(title: impl Into<String>, ok_label: &'static str) -> Confirmation {
        Confirmation {
            title: title.into(),
            description: None,
            ok_label,
            danger: false,
        }
    }

    pub fn danger(mut self) -> Confirmation {
        self.danger = true;
        self
    }

    pub fn description(mut self, description: impl Into<String>) -> Confirmation {
        self.description = Some(description.into());
        self
    }
}

/// A confirmation whose OK button runs `on_confirm`.
pub fn confirm(
    confirmation: Confirmation,
    on_confirm: impl Fn(&mut Window, &mut App) + 'static,
    window: &mut Window,
    cx: &mut App,
) {
    let on_confirm = Rc::new(on_confirm);
    window.open_alert_dialog(cx, move |alert, _, _| {
        let on_confirm = on_confirm.clone();
        // Recorded for text queries in UI tests; drawn as plain text.
        let title = SharedString::from(confirmation.title.clone());
        alert
            .title(title.clone().test_text(title))
            .when_some(confirmation.description.clone(), |alert, description| {
                let description = SharedString::from(description);
                alert.description(description.clone().test_text(description))
            })
            .confirm()
            .ok_text(confirmation.ok_label)
            .when(confirmation.danger, |alert| {
                alert.ok_variant(ButtonVariant::Danger)
            })
            .cancel_text("Cancel")
            .on_ok(move |_, window, cx| {
                on_confirm(window, cx);
                true
            })
    });
}

/// A confirmation whose OK button runs one operation.
pub fn confirm_operation(
    repository: Entity<Repository>,
    confirmation: Confirmation,
    operation: Operation,
    window: &mut Window,
    cx: &mut App,
) {
    confirm(
        confirmation,
        move |_, cx| {
            let operation = operation.clone();
            repository.update(cx, |repository, cx| repository.run(operation, cx));
        },
        window,
        cx,
    );
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BranchDropChoice {
    Merge(MergeMode),
    Rebase,
}

/// What merging `source` into `target` with `mode` does, for the dialog.
fn merge_meaning(mode: MergeMode, source: &str, target: &str) -> String {
    match mode {
        MergeMode::Default => format!(
            "Merges {source} into {target} as Git is configured to: a fast-forward when possible, otherwise a merge commit."
        ),
        MergeMode::FastForwardOnly => format!(
            "Moves {target} forward to {source}. Nothing changes if the branches have diverged."
        ),
        MergeMode::NoFastForward => format!(
            "Records a merge commit of {source} on {target}, even when {target} could just move forward."
        ),
        MergeMode::Squash => format!(
            "Stages all changes of {source} on {target} without committing them; {target} stays where it is. Commit to finish."
        ),
    }
}

fn merge_mode_select(window: &mut Window, cx: &mut App) -> Entity<SelectState<Vec<SharedString>>> {
    let labels: Vec<SharedString> = MergeMode::ALL
        .iter()
        .map(|mode| SharedString::from(mode.label()))
        .collect();
    cx.new(|cx| SelectState::new(labels, Some(IndexPath::default()), window, cx))
}

fn selected_row(select: &Entity<SelectState<Vec<SharedString>>>, cx: &App) -> usize {
    select
        .read(cx)
        .selected_index(cx)
        .map_or(0, |index| index.row)
}

/// Asks how to merge the local branch `source` into the checked-out branch.
/// The merge requires both tips and the checked-out branch to be as shown.
pub fn open_merge(
    repository: Entity<Repository>,
    source: String,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(snapshot) = repository.read(cx).snapshot().cloned() else {
        return;
    };
    let Some(expected_source) = snapshot.local_branch(&source).map(|branch| branch.oid) else {
        return;
    };
    let target_branch = snapshot.head_branch().map(str::to_string);
    let expected_target = snapshot.head_oid();
    let target: SharedString = target_branch
        .clone()
        .unwrap_or_else(|| "HEAD".into())
        .into();
    let reference = format!("refs/heads/{source}");
    let select = merge_mode_select(window, cx);
    window.open_dialog(cx, move |dialog, _, cx| {
        let mode = MergeMode::ALL
            .get(selected_row(&select, cx))
            .copied()
            .unwrap_or_default();
        let ok_select = select.clone();
        let repository = repository.clone();
        let reference = reference.clone();
        let target_branch = target_branch.clone();
        dialog
            .title(format!("Merge {source} into {target}"))
            .w(px(460.))
            .child(
                v_flex()
                    .gap_3()
                    .child(Select::new(&select).id("merge-mode"))
                    .child(
                        div()
                            .text_sm()
                            .text_color(cx.theme().muted_foreground)
                            .child(Label::new(merge_meaning(mode, &source, &target))),
                    ),
            )
            .footer(dialog_buttons("Merge"))
            .on_ok(move |_, _, cx| {
                let mode = MergeMode::ALL
                    .get(selected_row(&ok_select, cx))
                    .copied()
                    .unwrap_or_default();
                let operation = Operation::Merge {
                    reference: reference.clone(),
                    mode,
                    expected_source,
                    target_branch: target_branch.clone(),
                    expected_target,
                };
                repository.update(cx, |repository, cx| repository.run(operation, cx));
                true
            })
    });
}

/// Asks whether and how to merge `source` into `target`, or to rebase
/// `source` onto it, after `source` was dropped on the local branch `target`.
/// The branch that changes is checked out first when it isn't the current
/// branch `head`. Both tips shown are the ones the merge requires.
pub fn open_branch_drop(
    repository: Entity<Repository>,
    source: SharedString,
    source_remote: bool,
    target: SharedString,
    head: Option<SharedString>,
    window: &mut Window,
    cx: &mut App,
) {
    let reference = if source_remote {
        format!("refs/remotes/{source}")
    } else {
        format!("refs/heads/{source}")
    };
    let expected_source = repository.read(cx).snapshot().and_then(|snapshot| {
        snapshot
            .local_branches
            .iter()
            .map(|branch| (&branch.full_name, branch.oid))
            .chain(
                snapshot
                    .remote_branches
                    .iter()
                    .map(|branch| (&branch.full_name, branch.oid)),
            )
            .find(|(full_name, _)| **full_name == reference)
            .map(|(_, oid)| oid)
    });
    let (Some(expected_source), Some(expected_target)) =
        (expected_source, shown_branch_tip(&repository, &target, cx))
    else {
        return;
    };
    let mut choices: Vec<(BranchDropChoice, SharedString)> = MergeMode::ALL
        .iter()
        .map(|mode| {
            (
                BranchDropChoice::Merge(*mode),
                SharedString::from(mode.label()),
            )
        })
        .collect();
    if !source_remote {
        choices.push((
            BranchDropChoice::Rebase,
            format!("Rebase {source} onto {target}").into(),
        ));
    }
    let labels: Vec<SharedString> = choices.iter().map(|(_, label)| label.clone()).collect();
    let select = cx.new(|cx| SelectState::new(labels, Some(IndexPath::default()), window, cx));
    let title: SharedString = format!("Drop {source} on {target}").into();
    window.open_dialog(cx, move |dialog, _, cx| {
        let chosen = |select: &Entity<SelectState<Vec<SharedString>>>, cx: &App| {
            choices.get(selected_row(select, cx)).map_or(
                BranchDropChoice::Merge(MergeMode::Default),
                |(choice, _)| *choice,
            )
        };
        let choice = chosen(&select, cx);
        let (checkout, meaning) = match choice {
            BranchDropChoice::Merge(mode) => (&target, merge_meaning(mode, &source, &target)),
            BranchDropChoice::Rebase => (
                &source,
                format!("Replays the commits of {source} on top of {target}."),
            ),
        };
        let note = if head.as_ref() == Some(checkout) {
            meaning
        } else {
            format!("{meaning} {checkout} is checked out first.")
        };
        let ok_select = select.clone();
        let ok_choices = choices.clone();
        let repository = repository.clone();
        let reference = reference.clone();
        let (source, target, head) = (source.clone(), target.clone(), head.clone());
        dialog
            .title(title.clone())
            .w(px(460.))
            .child(
                v_flex()
                    .gap_3()
                    .child(Select::new(&select).id("branch-drop-choice"))
                    .child(
                        div()
                            .text_sm()
                            .text_color(cx.theme().muted_foreground)
                            .child(Label::new(note)),
                    ),
            )
            .footer(dialog_buttons("Continue"))
            .on_ok(move |_, _, cx| {
                let choice = ok_choices.get(selected_row(&ok_select, cx)).map_or(
                    BranchDropChoice::Merge(MergeMode::Default),
                    |(choice, _)| *choice,
                );
                // The switch and the merge or rebase run as two operations, so
                // each can be undone, and a failed switch stops the chain. The
                // merge then requires the dropped-on branch at its shown tip.
                let (checkout, operation) = match choice {
                    BranchDropChoice::Merge(mode) => (
                        target.clone(),
                        Operation::Merge {
                            reference: reference.clone(),
                            mode,
                            expected_source,
                            target_branch: Some(target.to_string()),
                            expected_target: Some(expected_target),
                        },
                    ),
                    BranchDropChoice::Rebase => (
                        source.clone(),
                        Operation::Rebase {
                            onto: target.to_string(),
                        },
                    ),
                };
                repository.update(cx, |repository, cx| {
                    if head.as_ref() == Some(&checkout) {
                        repository.run(operation, cx);
                    } else {
                        repository.run_then(
                            Operation::Switch(SwitchTarget::Local(checkout.to_string())),
                            cx,
                            move |repository, ok, cx| {
                                if ok {
                                    repository.run(operation, cx);
                                }
                            },
                        );
                    }
                });
                true
            })
    });
}

/// The tip of local branch `name` in the loaded snapshot: the state a
/// confirmation shows, which the operation then requires.
fn shown_branch_tip(repository: &Entity<Repository>, name: &str, cx: &App) -> Option<Oid> {
    repository
        .read(cx)
        .snapshot()
        .and_then(|snapshot| snapshot.local_branch(name))
        .map(|branch| branch.oid)
}

pub fn confirm_delete_branch(
    repository: Entity<Repository>,
    name: String,
    window: &mut Window,
    cx: &mut App,
) {
    let expected = shown_branch_tip(&repository, &name, cx);
    confirm_operation(
        repository,
        Confirmation::new(format!("Delete branch {name}?"), "Delete").danger(),
        Operation::DeleteBranch {
            name,
            force: false,
            expected,
        },
        window,
        cx,
    );
}

pub fn confirm_force_delete_branch(
    repository: Entity<Repository>,
    name: String,
    window: &mut Window,
    cx: &mut App,
) {
    let expected = shown_branch_tip(&repository, &name, cx);
    confirm_operation(
        repository,
        Confirmation::new(
            format!("{name} isn't fully merged. Deleting it may lose commits."),
            "Force Delete",
        )
        .danger(),
        Operation::DeleteBranch {
            name,
            force: true,
            expected,
        },
        window,
        cx,
    );
}

pub fn confirm_delete_remote_branch(
    repository: Entity<Repository>,
    remote: String,
    branch: String,
    window: &mut Window,
    cx: &mut App,
) {
    let full_name = format!("refs/remotes/{remote}/{branch}");
    let expected = repository.read(cx).snapshot().and_then(|snapshot| {
        snapshot
            .remote_branches
            .iter()
            .find(|candidate| candidate.full_name == full_name)
            .map(|candidate| candidate.oid)
    });
    confirm_operation(
        repository,
        Confirmation::new(
            format!("Delete {remote}/{branch} from the remote?"),
            "Delete",
        )
        .danger(),
        Operation::DeleteRemoteBranch {
            remote,
            branch,
            expected,
        },
        window,
        cx,
    );
}

pub fn confirm_stash_and_switch(
    repository: Entity<Repository>,
    target: SwitchTarget,
    window: &mut Window,
    cx: &mut App,
) {
    confirm_operation(
        repository,
        Confirmation::new(
            format!("Your local changes would be overwritten by switching to {target}."),
            "Stash & Switch",
        ),
        Operation::StashAndSwitch(target),
        window,
        cx,
    );
}

/// Writes the active profile's identity, signing and SSH key into the
/// repository's `.git/config` after listing the exact entries.
pub fn confirm_apply_identity(repository: Entity<Repository>, window: &mut Window, cx: &mut App) {
    let services = AppServices::global(cx);
    let profile = services.active_profile().clone();
    let pairs = crate::profile::repository_config(&profile, &services.signing_tools);
    let listing = pairs
        .iter()
        .map(|(key, value)| format!("{key} = {value}"))
        .collect::<Vec<_>>()
        .join("\n");
    confirm_operation(
        repository,
        Confirmation::new(
            format!("Apply profile “{}” to this repository?", profile.name),
            "Apply",
        )
        .description(format!(
            "Ryft writes these entries to .git/config:\n{listing}"
        )),
        Operation::SetLocalConfig(pairs),
        window,
        cx,
    );
}

pub fn open_stash(repository: Entity<Repository>, window: &mut Window, cx: &mut App) {
    let message = cx.new(|cx| InputState::new(window, cx).placeholder("Message (optional)"));
    let include_untracked = cx.new(|_| true);
    let focused = Rc::new(Cell::new(false));
    window.open_dialog(cx, move |dialog, window, cx| {
        focus_once(&focused, &message, window, cx);
        let checked = *include_untracked.read(cx);
        let toggle = include_untracked.clone();
        let ok_message = message.clone();
        let ok_untracked = include_untracked.clone();
        let repository = repository.clone();
        dialog
            .title("Stash Changes")
            .w(px(440.))
            .child(
                v_flex()
                    .gap_3()
                    .child(Input::new(&message).id("stash-message"))
                    .child(
                        Checkbox::new("stash-include-untracked")
                            .label("Include untracked files")
                            .checked(checked)
                            .on_change(move |checked: &bool, _, cx| {
                                let checked = *checked;
                                toggle.update(cx, |value, cx| {
                                    *value = checked;
                                    cx.notify();
                                });
                            }),
                    ),
            )
            .footer(dialog_buttons("Stash"))
            .on_ok(move |_, _, cx| {
                let message = ok_message.read(cx).value().trim().to_string();
                let operation = Operation::StashPush {
                    message: (!message.is_empty()).then_some(message),
                    include_untracked: *ok_untracked.read(cx),
                };
                repository.update(cx, |repository, cx| repository.run(operation, cx));
                true
            })
    });
}

pub fn confirm_drop_stash(
    repository: Entity<Repository>,
    index: usize,
    window: &mut Window,
    cx: &mut App,
) {
    let expected = repository.read(cx).snapshot().and_then(|snapshot| {
        snapshot
            .stashes
            .iter()
            .find(|stash| stash.index == index)
            .map(|stash| stash.oid)
    });
    confirm_operation(
        repository,
        Confirmation::new(format!("Drop stash@{{{index}}}?"), "Drop").danger(),
        Operation::StashDrop { index, expected },
        window,
        cx,
    );
}

pub fn confirm_abort(
    repository: Entity<Repository>,
    kind: SequenceKind,
    window: &mut Window,
    cx: &mut App,
) {
    confirm_operation(
        repository,
        Confirmation::new(
            format!(
                "Abort the {}? Your conflict resolutions will be lost.",
                kind.label().to_lowercase()
            ),
            "Abort",
        )
        .danger(),
        Operation::Abort(kind),
        window,
        cx,
    );
}

/// Sends exactly one reply to a credential prompt, whichever way the dialog closes.
#[derive(Clone)]
struct PromptResponder(Rc<RefCell<Option<std::sync::mpsc::SyncSender<PromptReply>>>>);

impl PromptResponder {
    fn send(&self, reply: PromptReply) {
        if let Some(sender) = self.0.borrow_mut().take()
            && sender.send(reply).is_err()
        {
            tracing::debug!("credential prompt was abandoned by git");
        }
    }
}

pub fn choose_push_remote(
    repository: Entity<Repository>,
    branch: String,
    remotes: Vec<SharedString>,
    window: &mut Window,
    cx: &mut App,
) {
    let select = cx.new(|cx| SelectState::new(remotes, Some(IndexPath::default()), window, cx));
    window.open_dialog(cx, move |dialog, _, cx| {
        let repository = repository.clone();
        let ok_select = select.clone();
        let ok_branch = branch.clone();
        dialog
            .title(format!("Publish {branch}"))
            .w(px(420.))
            .child(
                v_flex()
                    .gap_2()
                    .child(
                        div()
                            .text_sm()
                            .text_color(cx.theme().muted_foreground)
                            .child("Choose the remote to publish this branch to."),
                    )
                    .child(Select::new(&select).id("push-remote")),
            )
            .footer(dialog_buttons("Push"))
            .on_ok(move |_, _, cx| {
                let Some(remote) = ok_select.read(cx).selected_value().cloned() else {
                    return false;
                };
                let operation = Operation::Push {
                    remote: remote.to_string(),
                    local_branch: ok_branch.clone(),
                    remote_branch: ok_branch.clone(),
                    set_upstream: true,
                    expected_local: None,
                };
                repository.update(cx, |repository, cx| repository.run(operation, cx));
                true
            })
    });
}

/// Derives a directory name from a clone URL or local path: the last path
/// segment without `.git`. Windows paths separate segments with `\`.
pub fn repository_name_from_url(url: &str) -> String {
    let trimmed = url.trim().trim_end_matches(['/', '\\']);
    let last = trimmed.rsplit(['/', '\\', ':']).next().unwrap_or(trimmed);
    last.strip_suffix(".git").unwrap_or(last).to_string()
}

pub(crate) fn default_clone_parent(cx: &App) -> PathBuf {
    AppServices::global(cx)
        .active_profile()
        .clone_directory
        .clone()
        .unwrap_or_else(fallback_clone_parent)
}

/// Where clones go for a profile without a clone folder.
pub(crate) fn fallback_clone_parent() -> PathBuf {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"));
    let developer = home.join("Developer");
    if developer.is_dir() { developer } else { home }
}

pub fn open_clone(workspace: WeakEntity<Workspace>, window: &mut Window, cx: &mut App) {
    crate::telemetry::view_opened(ryft_telemetry::event::View::CloneDialog, cx);
    let url = cx.new(|cx| {
        InputState::new(window, cx).placeholder("https://github.com/owner/repository.git")
    });
    let name = cx.new(|cx| InputState::new(window, cx).placeholder("Folder name"));
    let parent = cx.new(|cx| default_clone_parent(cx));
    let name_edited = Rc::new(Cell::new(false));
    let derive_name = name.clone();
    let derive_edited = name_edited.clone();
    window
        .subscribe(&url, cx, move |url, event: &InputEvent, window, cx| {
            if matches!(event, InputEvent::Change) && !derive_edited.get() {
                let derived = repository_name_from_url(&url.read(cx).value());
                derive_name.update(cx, |name, cx| name.set_value(derived, window, cx));
            }
        })
        .detach();
    let edited = name_edited.clone();
    window
        .subscribe(&name, cx, move |_, event: &InputEvent, _, _| {
            if matches!(event, InputEvent::Change) {
                edited.set(true);
            }
        })
        .detach();
    let pick_url = url.clone();
    let pick_name = name.clone();
    let pick_edited = name_edited.clone();
    // The URL picked from the GitHub list, to tell such clones apart.
    let picked_url: Rc<RefCell<Option<String>>> = Rc::default();
    let pick_picked = picked_url.clone();
    let repositories = github::repository_section(
        move |repository, window, cx| {
            let clone_url = repository.clone_url.clone();
            let folder = repository.name.clone();
            pick_url.update(cx, |input, cx| input.set_value(clone_url, window, cx));
            pick_name.update(cx, |input, cx| input.set_value(folder, window, cx));
            pick_edited.set(false);
            *pick_picked.borrow_mut() = Some(repository.clone_url.trim().to_string());
        },
        window,
        cx,
    );
    let focused = Rc::new(Cell::new(false));
    window.open_dialog(cx, move |dialog, window, cx| {
        focus_once(&focused, &url, window, cx);
        let destination = parent.read(cx).clone();
        let browse_parent = parent.clone();
        let ok_url = url.clone();
        let ok_name = name.clone();
        let ok_parent = parent.clone();
        let workspace = workspace.clone();
        let ok_picked = picked_url.clone();
        dialog
            .title("Clone Repository")
            .w(px(520.))
            .child(
                v_flex()
                    .gap_3()
                    .when_some(repositories.clone(), |this, repositories| {
                        this.child(repositories)
                    })
                    .child(
                        v_flex()
                            .gap_1()
                            .child(div().text_xs().child("Repository URL"))
                            .child(Input::new(&url).id("clone-url")),
                    )
                    .child(
                        v_flex()
                            .gap_1()
                            .child(div().text_xs().child("Parent folder"))
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .truncate()
                                            .text_sm()
                                            .text_color(cx.theme().muted_foreground)
                                            .child(destination.display().to_string()),
                                    )
                                    .child(
                                        Button::new("clone-browse")
                                            .outline()
                                            .small()
                                            .label("Browse…")
                                            .on_click(move |_, _, cx| {
                                                browse_for_parent(browse_parent.clone(), cx)
                                            }),
                                    ),
                            ),
                    )
                    .child(
                        v_flex()
                            .gap_1()
                            .child(div().text_xs().child("Name"))
                            .child(Input::new(&name).id("clone-name")),
                    ),
            )
            .footer(dialog_buttons("Clone"))
            .on_ok(move |_, window, cx| {
                let url = ok_url.read(cx).value().trim().to_string();
                let name = ok_name.read(cx).value().trim().to_string();
                if url.is_empty() || name.is_empty() || name.contains('/') {
                    return false;
                }
                let parent = ok_parent.read(cx).clone();
                let from_github_list = ok_picked.borrow().as_deref() == Some(url.as_str());
                workspace
                    .update(cx, |workspace, cx| {
                        workspace.start_clone(url, parent, name, from_github_list, window, cx)
                    })
                    .log_err();
                true
            })
    });
}

fn browse_for_parent(parent: Entity<PathBuf>, cx: &mut App) {
    let paths = cx.prompt_for_paths(PathPromptOptions {
        files: false,
        directories: true,
        multiple: false,
        prompt: Some("Choose".into()),
    });
    cx.spawn(async move |cx| {
        let Ok(Ok(Some(paths))) = paths.await else {
            return;
        };
        if let Some(path) = paths.into_iter().next() {
            cx.update(|cx| {
                parent.update(cx, |parent, cx| {
                    *parent = path;
                    cx.notify();
                })
            });
        }
    })
    .detach();
}

pub fn open_prompt(request: PromptRequest, window: &mut Window, cx: &mut App) {
    let PromptRequest {
        prompt,
        kind,
        session,
        reply,
    } = request;
    let responder = PromptResponder(Rc::new(RefCell::new(Some(reply))));
    let masked = matches!(
        kind,
        PromptKind::Password { .. } | PromptKind::Passphrase { .. }
    );
    let input = cx.new(|cx| InputState::new(window, cx).masked(masked));
    let save_token = cx.new(|_| true);
    let remember_passphrase = cx.new(|_| true);
    let focused = Rc::new(Cell::new(false));
    let (title, input_label, ok_label): (SharedString, Option<&'static str>, &'static str) =
        match &kind {
            PromptKind::HostKeyConfirm => ("Unknown host".into(), None, "Trust Host"),
            PromptKind::Passphrase { .. } => (
                if prompt.trim_start().starts_with("Enter passphrase for \"") {
                    "Unlock signing key".into()
                } else {
                    "Unlock SSH key".into()
                },
                Some("Passphrase"),
                "Unlock",
            ),
            PromptKind::Username { url } => (
                format!("Sign in to {url}").into(),
                Some("Username"),
                "Continue",
            ),
            PromptKind::Password { host, .. } => (
                format!("Sign in to {host}").into(),
                Some("Password or access token"),
                "Sign In",
            ),
            PromptKind::Other => ("Git needs input".into(), Some("Answer"), "Continue"),
        };
    let is_password = matches!(kind, PromptKind::Password { .. });
    let is_host_key = kind == PromptKind::HostKeyConfirm;
    let can_remember = match &kind {
        PromptKind::Passphrase { key } => matching_key(
            key.as_deref(),
            session.rememberable_keys.iter().map(String::as_str),
        )
        .is_some(),
        _ => false,
    };
    let profile_name = session.profile_name.clone();
    window.open_dialog(cx, move |dialog, window, cx| {
        if input_label.is_some() {
            focus_once(&focused, &input, window, cx);
        }
        let checked = *save_token.read(cx);
        let toggle = save_token.clone();
        let remember_checked = *remember_passphrase.read(cx);
        let remember_toggle = remember_passphrase.clone();
        let ok_remember = remember_passphrase.clone();
        let ok_responder = responder.clone();
        let cancel_responder = responder.clone();
        let close_responder = responder.clone();
        let ok_input = input.clone();
        let ok_save = save_token.clone();
        dialog
            .title(title.clone())
            .w(px(480.))
            .child(
                v_flex()
                    .gap_3()
                    .child(
                        div()
                            .text_sm()
                            .when(is_host_key, |this| {
                                this.font_family(cx.theme().mono_font_family.clone())
                                    .text_xs()
                            })
                            .text_color(cx.theme().muted_foreground)
                            .child(prompt.trim().to_string()),
                    )
                    .when_some(input_label, |this, label| {
                        this.child(
                            v_flex()
                                .gap_1()
                                .child(div().text_xs().child(label))
                                .child(Input::new(&input).id("prompt-input")),
                        )
                    })
                    .when(is_password, |this| {
                        this.child(
                            Checkbox::new("prompt-save-token")
                                .label(format!(
                                    "Save token to keychain for profile “{profile_name}”"
                                ))
                                .checked(checked)
                                .on_change(move |checked: &bool, _, cx| {
                                    let checked = *checked;
                                    toggle.update(cx, |value, cx| {
                                        *value = checked;
                                        cx.notify();
                                    });
                                }),
                        )
                    })
                    .when(can_remember, |this| {
                        this.child(
                            Checkbox::new("prompt-remember-passphrase")
                                .label("Remember passphrase in the system keychain")
                                .checked(remember_checked)
                                .on_change(move |checked: &bool, _, cx| {
                                    let checked = *checked;
                                    remember_toggle.update(cx, |value, cx| {
                                        *value = checked;
                                        cx.notify();
                                    });
                                }),
                        )
                    }),
            )
            .footer(dialog_buttons(ok_label))
            .on_ok(move |_, _, cx| {
                let answer = if is_host_key {
                    "yes".to_string()
                } else {
                    ok_input.read(cx).value().to_string()
                };
                ok_responder.send(PromptReply {
                    answer: Some(answer),
                    save_token: is_password && *ok_save.read(cx),
                    remember_passphrase: can_remember && *ok_remember.read(cx),
                });
                true
            })
            .on_cancel(move |_, _, _| {
                cancel_responder.send(PromptReply {
                    answer: is_host_key.then(|| "no".to_string()),
                    ..PromptReply::default()
                });
                true
            })
            .on_close(move |_, _, _| close_responder.send(PromptReply::default()))
    });
}

#[cfg(test)]
mod tests {
    use super::{branch_name_error, repository_name_from_url};

    #[test]
    fn branch_names_are_validated() {
        let existing = vec!["main".to_string(), "feature/login".to_string()];
        assert_eq!(branch_name_error("", &existing, None), None);
        assert_eq!(branch_name_error("feature/new", &existing, None), None);
        assert_eq!(
            branch_name_error("bad name", &existing, None).as_deref(),
            Some("Invalid branch name")
        );
        assert_eq!(
            branch_name_error("a..b", &existing, None).as_deref(),
            Some("Invalid branch name")
        );
        assert_eq!(
            branch_name_error("main", &existing, None).as_deref(),
            Some("A branch named main already exists")
        );
        assert_eq!(branch_name_error("main", &existing, Some("main")), None);
    }

    #[test]
    fn clone_names_come_from_the_last_url_segment() {
        for (url, name) in [
            ("https://github.com/rust-lang/log.git", "log"),
            ("https://github.com/rust-lang/log/", "log"),
            ("git@github-work:rust-lang/log.git", "log"),
            ("git@example.com:log.git", "log"),
            ("file:///tmp/remote.git", "remote"),
            ("file://C:\\Users\\ada\\remote.git", "remote"),
            ("C:\\repos\\log\\", "log"),
        ] {
            assert_eq!(repository_name_from_url(url), name, "{url}");
        }
    }
}
