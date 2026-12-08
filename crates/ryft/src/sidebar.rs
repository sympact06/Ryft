use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::Path,
    rc::Rc,
    sync::Arc,
};

use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Sizable as _, StyledExt as _, h_flex,
    input::{Input, InputEvent, InputState},
    list::ListItem,
    menu::PopupMenu,
    skeleton::Skeleton,
    tree::{TreeEntry, TreeEvent, TreeItem, TreeState, tree},
    v_flex,
};
use gpui_kit::{
    Action, App, AppContext as _, ClickEvent, Context, Entity, FocusHandle,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, div,
    prelude::FluentBuilder as _, px,
};
use ryft_git::{HeadState, Oid, RepoSnapshot, SubmoduleState};
use ryft_github::CheckState;

use crate::{
    CheckoutBranch, CheckoutCommit, CheckoutPullRequest, CheckoutRemoteBranch,
    CompareBranchChanges, CompareWithHead, ControlWorkflowRun, CopyText, CreateBranchForIssue,
    CreatePullRequest, DeleteBranchPrompt, DeleteRemoteBranchPrompt, DeleteRemoteTagPrompt,
    DeleteTagPrompt, ForcePushBranch, MergeBranch, NewBranchAt, NewWorktree, OpenRecentRepository,
    OpenUrl, PruneWorktrees, PushBranch, PushTag, RebaseOntoBranch, RemoveWorktreePrompt,
    RenameBranchPrompt, ResultExt as _, RevealPath, SignInToGitHub, StashActionKind, StashAt,
    UpdateSubmodule,
    github::{GitHubRepository, RunControl, check_icon, run_label},
    graph_view::{DraggedBranch, drag_preview, drop_on_branch, drop_target_style},
    keyed_id,
    repository::{Repository, Selection, short_sha},
};

const SECTION_LOCAL: &str = "section:local";
const SECTION_REMOTE: &str = "section:remote";
const SECTION_TAGS: &str = "section:tags";
const SECTION_STASHES: &str = "section:stashes";
const SECTION_SUBMODULES: &str = "section:submodules";
const SECTION_WORKTREES: &str = "section:worktrees";
const SECTION_PULLS: &str = "section:pull-requests";
const SECTION_ACTIONS: &str = "section:actions";
const SECTION_GITHUB: &str = "section:github";
const SECTION_ISSUES: &str = "section:issues";
const SIDEBAR_RUN_LIMIT: usize = 15;

#[derive(Clone, Debug)]
pub enum LeafKind {
    Local {
        is_head: bool,
        /// The repository's main branch, pinned above the others.
        is_default: bool,
        ahead: usize,
        behind: usize,
        has_upstream: bool,
    },
    Remote {
        remote: SharedString,
        branch: SharedString,
        is_default: bool,
    },
    Tag,
    Stash {
        index: usize,
    },
    PullRequest {
        number: u64,
        url: SharedString,
        draft: bool,
        checks: Option<CheckState>,
    },
    WorkflowRun {
        id: u64,
        state: CheckState,
        workflow: SharedString,
        url: SharedString,
    },
    Issue {
        number: u64,
        url: SharedString,
    },
    GitHubSignIn,
    /// `path` is relative to the repository; the leaf's name is absolute.
    Submodule {
        path: SharedString,
        state: SubmoduleState,
    },
    /// `path` is absolute, like the leaf's name.
    Worktree {
        path: SharedString,
        is_main: bool,
        is_current: bool,
        prunable: bool,
    },
}

#[derive(Clone, Debug)]
pub struct Leaf {
    pub kind: LeafKind,
    pub name: SharedString,
    pub label: SharedString,
    pub oid: Oid,
}

#[derive(Default)]
struct FolderNode {
    /// Shown above the folders under its full name, so it never hides in one.
    pinned: Option<(String, SharedString)>,
    folders: BTreeMap<String, FolderNode>,
    leaves: Vec<(String, SharedString)>,
}

impl FolderNode {
    fn insert(&mut self, path: &str, id: SharedString) {
        match path.split_once('/') {
            Some((folder, rest)) if !folder.is_empty() && !rest.is_empty() => self
                .folders
                .entry(folder.to_string())
                .or_default()
                .insert(rest, id),
            _ => self.leaves.push((path.to_string(), id)),
        }
    }

    fn is_empty(&self) -> bool {
        self.pinned.is_none() && self.folders.is_empty() && self.leaves.is_empty()
    }

    fn into_items(
        self,
        prefix: &str,
        collapsed: &HashSet<SharedString>,
        force_expanded: bool,
    ) -> Vec<TreeItem> {
        let mut items = Vec::new();
        if let Some((label, id)) = self.pinned {
            items.push(TreeItem::new(id, label));
        }
        for (name, node) in self.folders {
            let id: SharedString = format!("{prefix}/{name}").into();
            let expanded = force_expanded || !collapsed.contains(&id);
            let children = node.into_items(&id, collapsed, force_expanded);
            items.push(
                TreeItem::new(id, name)
                    .expanded(expanded)
                    .children(children),
            );
        }
        for (label, id) in self.leaves {
            items.push(TreeItem::new(id, label));
        }
        items
    }
}

struct TreeModel {
    items: Vec<TreeItem>,
    leaves: HashMap<SharedString, Leaf>,
    counts: HashMap<SharedString, usize>,
}

/// A branch in a folder shows its last path segment; a pinned one shows its
/// full name, since it sits above the folders.
fn branch_label(name: &str, pinned: bool) -> SharedString {
    if pinned {
        return name.to_string().into();
    }
    name.rsplit('/').next().unwrap_or(name).to_string().into()
}

fn build_tree(
    snapshot: &RepoSnapshot,
    github: &GitHubRepository,
    workdir: &Path,
    filter: &str,
    collapsed: &HashSet<SharedString>,
) -> TreeModel {
    let filter = filter.trim().to_lowercase();
    let filtering = !filter.is_empty();
    let matches = |name: &str| !filtering || name.to_lowercase().contains(&filter);
    let mut leaves = HashMap::new();
    let mut counts = HashMap::new();
    let mut items = Vec::new();

    let mut section = |id: &'static str,
                       label: &'static str,
                       children: Vec<TreeItem>,
                       count: usize,
                       items: &mut Vec<TreeItem>| {
        if filtering && count == 0 {
            return;
        }
        let id = SharedString::from(id);
        counts.insert(id.clone(), count);
        items.push(
            TreeItem::new(id.clone(), label)
                .expanded(filtering || !collapsed.contains(&id))
                .children(children),
        );
    };

    // GitHub knows the default branch for sure; the remote's HEAD is a copy
    // of it from the last clone or fetch.
    let default_branch = github
        .default_branch()
        .or(snapshot.default_branch.as_deref());
    let mut local = FolderNode::default();
    let mut local_count = 0;
    for branch in &snapshot.local_branches {
        if !matches(&branch.name) {
            continue;
        }
        local_count += 1;
        let id = SharedString::from(branch.full_name.clone());
        let is_default = default_branch == Some(branch.name.as_str());
        if is_default {
            local.pinned = Some((branch.name.clone(), id.clone()));
        } else {
            local.insert(&branch.name, id.clone());
        }
        let (ahead, behind, has_upstream) =
            branch.upstream.as_ref().map_or((0, 0, false), |upstream| {
                (upstream.ahead, upstream.behind, true)
            });
        leaves.insert(
            id,
            Leaf {
                kind: LeafKind::Local {
                    is_head: branch.is_head,
                    is_default,
                    ahead,
                    behind,
                    has_upstream,
                },
                name: branch.name.clone().into(),
                label: branch_label(&branch.name, is_default),
                oid: branch.oid,
            },
        );
    }
    section(
        SECTION_LOCAL,
        "LOCAL",
        local.into_items("folder:local", collapsed, filtering),
        local_count,
        &mut items,
    );

    let mut remotes: BTreeMap<String, FolderNode> = snapshot
        .remotes
        .iter()
        .map(|remote| (remote.name.clone(), FolderNode::default()))
        .collect();
    let mut remote_count = 0;
    for branch in &snapshot.remote_branches {
        let display = format!("{}/{}", branch.remote, branch.name);
        if !matches(&display) {
            continue;
        }
        remote_count += 1;
        let id = SharedString::from(branch.full_name.clone());
        let is_default = default_branch == Some(branch.name.as_str());
        let node = remotes.entry(branch.remote.clone()).or_default();
        if is_default {
            node.pinned = Some((branch.name.clone(), id.clone()));
        } else {
            node.insert(&branch.name, id.clone());
        }
        leaves.insert(
            id,
            Leaf {
                kind: LeafKind::Remote {
                    remote: branch.remote.clone().into(),
                    branch: branch.name.clone().into(),
                    is_default,
                },
                name: display.into(),
                label: branch_label(&branch.name, is_default),
                oid: branch.oid,
            },
        );
    }
    let remote_items = remotes
        .into_iter()
        .filter(|(_, node)| !filtering || !node.is_empty())
        .map(|(name, node)| {
            let id: SharedString = format!("remote:{name}").into();
            let expanded = filtering || !collapsed.contains(&id);
            let children = node.into_items(&format!("folder:remote:{name}"), collapsed, filtering);
            TreeItem::new(id, name)
                .expanded(expanded)
                .children(children)
        })
        .collect();
    section(
        SECTION_REMOTE,
        "REMOTE",
        remote_items,
        remote_count,
        &mut items,
    );

    if github.remote().is_some() {
        if github.is_signed_in() {
            let mut pull_items = Vec::new();
            for pull in github.pulls() {
                let label = format!("#{} {}", pull.number, pull.title);
                if !matches(&label) {
                    continue;
                }
                let id: SharedString = format!("pr:{}", pull.number).into();
                let head = ryft_git::parse_oid(&pull.head.sha).unwrap_or(Oid::ZERO_SHA1);
                pull_items.push(TreeItem::new(id.clone(), label.clone()));
                leaves.insert(
                    id,
                    Leaf {
                        kind: LeafKind::PullRequest {
                            number: pull.number,
                            url: pull.html_url.clone().into(),
                            draft: pull.draft,
                            checks: github.checks(head).map(|checks| checks.state),
                        },
                        name: pull.head.branch.clone().into(),
                        label: label.into(),
                        oid: head,
                    },
                );
            }
            let pull_count = pull_items.len();
            section(
                SECTION_PULLS,
                "PULL REQUESTS",
                pull_items,
                pull_count,
                &mut items,
            );

            let mut run_items = Vec::new();
            for run in github.runs() {
                if run_items.len() == SIDEBAR_RUN_LIMIT {
                    break;
                }
                if !matches(&run.display_title) && !matches(run.workflow_name()) {
                    continue;
                }
                let id: SharedString = format!("run:{}", run.id).into();
                run_items.push(TreeItem::new(id.clone(), run.display_title.clone()));
                leaves.insert(
                    id,
                    Leaf {
                        kind: LeafKind::WorkflowRun {
                            id: run.id,
                            state: run.state(),
                            workflow: run.workflow_name().to_string().into(),
                            url: run.html_url.clone().into(),
                        },
                        name: run_label(run),
                        label: run.display_title.clone().into(),
                        oid: ryft_git::parse_oid(&run.head_sha).unwrap_or(Oid::ZERO_SHA1),
                    },
                );
            }
            let run_count = run_items.len();
            section(SECTION_ACTIONS, "ACTIONS", run_items, run_count, &mut items);

            let mut issue_items = Vec::new();
            for issue in github.issues() {
                let label = format!("#{} {}", issue.number, issue.title);
                if !matches(&label) {
                    continue;
                }
                let id: SharedString = format!("issue:{}", issue.number).into();
                issue_items.push(TreeItem::new(id.clone(), label.clone()));
                leaves.insert(
                    id,
                    Leaf {
                        kind: LeafKind::Issue {
                            number: issue.number,
                            url: issue.html_url.clone().into(),
                        },
                        name: label.clone().into(),
                        label: label.into(),
                        oid: Oid::ZERO_SHA1,
                    },
                );
            }
            let issue_count = issue_items.len();
            section(
                SECTION_ISSUES,
                "ISSUES",
                issue_items,
                issue_count,
                &mut items,
            );
        } else {
            let label = if github.sign_in_rejected() {
                "Sign in to GitHub again"
            } else {
                "Sign in to GitHub"
            };
            if matches(label) {
                let id = SharedString::from("github:sign-in");
                leaves.insert(
                    id.clone(),
                    Leaf {
                        kind: LeafKind::GitHubSignIn,
                        name: label.into(),
                        label: label.into(),
                        oid: Oid::ZERO_SHA1,
                    },
                );
                section(
                    SECTION_GITHUB,
                    "GITHUB",
                    vec![TreeItem::new(id, label)],
                    1,
                    &mut items,
                );
            }
        }
    }
    let mut tags = FolderNode::default();
    let mut tag_count = 0;
    for tag in &snapshot.tags {
        if !matches(&tag.name) {
            continue;
        }
        tag_count += 1;
        let id: SharedString = format!("refs/tags/{}", tag.name).into();
        tags.insert(&tag.name, id.clone());
        leaves.insert(
            id,
            Leaf {
                kind: LeafKind::Tag,
                name: tag.name.clone().into(),
                label: tag
                    .name
                    .rsplit('/')
                    .next()
                    .unwrap_or(&tag.name)
                    .to_string()
                    .into(),
                oid: tag.oid,
            },
        );
    }
    section(
        SECTION_TAGS,
        "TAGS",
        tags.into_items("folder:tags", collapsed, filtering),
        tag_count,
        &mut items,
    );

    let mut stash_items = Vec::new();
    for stash in &snapshot.stashes {
        if !matches(&stash.message) {
            continue;
        }
        let id: SharedString = format!("stash@{{{}}}", stash.index).into();
        stash_items.push(TreeItem::new(id.clone(), stash.message.clone()));
        leaves.insert(
            id,
            Leaf {
                kind: LeafKind::Stash { index: stash.index },
                name: format!("stash@{{{}}}", stash.index).into(),
                label: stash.message.clone().into(),
                oid: stash.oid,
            },
        );
    }
    let stash_count = stash_items.len();
    section(
        SECTION_STASHES,
        "STASHES",
        stash_items,
        stash_count,
        &mut items,
    );

    if !snapshot.submodules.is_empty() {
        let mut submodule_items = Vec::new();
        for submodule in &snapshot.submodules {
            if !matches(&submodule.path) {
                continue;
            }
            let id: SharedString = format!("submodule:{}", submodule.path).into();
            submodule_items.push(TreeItem::new(id.clone(), submodule.path.clone()));
            leaves.insert(
                id,
                Leaf {
                    kind: LeafKind::Submodule {
                        path: submodule.path.clone().into(),
                        state: submodule.state,
                    },
                    name: workdir.join(&submodule.path).display().to_string().into(),
                    label: submodule.path.clone().into(),
                    oid: submodule.head.unwrap_or(Oid::ZERO_SHA1),
                },
            );
        }
        let submodule_count = submodule_items.len();
        section(
            SECTION_SUBMODULES,
            "SUBMODULES",
            submodule_items,
            submodule_count,
            &mut items,
        );
    }

    if !snapshot.worktrees.is_empty() {
        let mut worktree_items = Vec::new();
        for worktree in &snapshot.worktrees {
            let path = worktree.path.display().to_string();
            let suffix = if worktree.prunable {
                "missing"
            } else {
                worktree.branch.as_deref().unwrap_or("detached")
            };
            let label = format!("{} · {suffix}", ryft_git::folder_name(&worktree.path));
            if !matches(&path) && !matches(&label) {
                continue;
            }
            let id: SharedString = format!("worktree:{path}").into();
            worktree_items.push(TreeItem::new(id.clone(), label.clone()));
            leaves.insert(
                id,
                Leaf {
                    kind: LeafKind::Worktree {
                        path: path.clone().into(),
                        is_main: worktree.is_main,
                        is_current: worktree.is_current,
                        prunable: worktree.prunable,
                    },
                    name: path.into(),
                    label: label.into(),
                    oid: worktree.head.unwrap_or(Oid::ZERO_SHA1),
                },
            );
        }
        let worktree_count = worktree_items.len();
        section(
            SECTION_WORKTREES,
            "WORKTREES",
            worktree_items,
            worktree_count,
            &mut items,
        );
    }

    TreeModel {
        items,
        leaves,
        counts,
    }
}

pub struct Sidebar {
    repository: Entity<Repository>,
    github: Entity<GitHubRepository>,
    tree: Entity<TreeState>,
    filter: Entity<InputState>,
    focus_handle: FocusHandle,
    leaves: Rc<HashMap<SharedString, Leaf>>,
    counts: Rc<HashMap<SharedString, usize>>,
    collapsed: HashSet<SharedString>,
    built_for: Option<(usize, SharedString, u64)>,
    _subscriptions: Vec<Subscription>,
}

impl Sidebar {
    pub fn new(
        repository: Entity<Repository>,
        github: Entity<GitHubRepository>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let tree = cx.new(|cx| TreeState::new(cx));
        let filter = cx.new(|cx| InputState::new(window, cx).placeholder("Filter branches"));
        let subscriptions = vec![
            cx.observe(&repository, |this, _, cx| this.rebuild(false, cx)),
            cx.observe(&github, |this, _, cx| this.rebuild(false, cx)),
            cx.subscribe(&filter, |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.rebuild(true, cx);
                }
            }),
            cx.subscribe(&tree, |this, _, event: &TreeEvent, cx| match event {
                TreeEvent::Expanded(id) => {
                    this.collapsed.remove(id);
                    if id == SECTION_PULLS || id == SECTION_ISSUES {
                        this.github
                            .update(cx, |github, cx| github.refresh_lists_if_stale(cx));
                    }
                }
                TreeEvent::Collapsed(id) => {
                    this.collapsed.insert(id.clone());
                }
            }),
        ];
        let mut sidebar = Self {
            repository,
            github,
            tree,
            filter,
            focus_handle: cx.focus_handle(),
            leaves: Rc::default(),
            counts: Rc::default(),
            collapsed: HashSet::new(),
            built_for: None,
            _subscriptions: subscriptions,
        };
        sidebar.rebuild(true, cx);
        sidebar
    }

    pub fn leaf(&self, id: &str) -> Option<&Leaf> {
        self.leaves.get(id)
    }

    fn rebuild(&mut self, force: bool, cx: &mut Context<Self>) {
        let repository = self.repository.read(cx);
        let Some(snapshot) = repository.snapshot().cloned() else {
            return;
        };
        let workdir = repository.workdir().to_path_buf();
        let filter = self.filter.read(cx).value();
        let github = self.github.read(cx);
        let key = (
            Arc::as_ptr(&snapshot) as usize,
            filter.clone(),
            github.version(),
        );
        if !force && self.built_for.as_ref() == Some(&key) {
            return;
        }
        self.built_for = Some(key);
        let model = build_tree(&snapshot, github, &workdir, &filter, &self.collapsed);
        self.leaves = Rc::new(model.leaves);
        self.counts = Rc::new(model.counts);
        self.tree
            .update(cx, |tree, cx| tree.set_items(model.items, cx));
        cx.notify();
    }

    fn activate_leaf(&mut self, id: &SharedString, cx: &mut Context<Self>) {
        let Some(leaf) = self.leaves.get(id).cloned() else {
            return;
        };
        let selection = match leaf.kind {
            LeafKind::Stash { index } => Selection::Stash {
                index,
                oid: leaf.oid,
            },
            LeafKind::PullRequest { number, .. } => Selection::PullRequest(number),
            LeafKind::WorkflowRun { id, .. } => Selection::WorkflowRun(id),
            LeafKind::Issue { number, .. } => Selection::Issue(number),
            LeafKind::GitHubSignIn | LeafKind::Submodule { .. } => return,
            LeafKind::Worktree { .. } if leaf.oid.is_zero() => return,
            _ => Selection::Commit(leaf.oid),
        };
        self.repository
            .update(cx, |repository, cx| repository.select(selection, cx));
    }

    fn render_nav(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let repository = self.repository.read(cx);
        let status = repository.status();
        let change_count = status.staged.len() + status.unstaged.len() + status.conflicted.len();
        let selection = repository.selection();
        let head_label: SharedString = match repository.snapshot().map(|snapshot| &snapshot.head) {
            Some(HeadState::Branch { name, .. }) => format!("HEAD → {name}").into(),
            Some(HeadState::Detached { oid }) => format!("HEAD → {}", short_sha(*oid)).into(),
            Some(HeadState::Unborn { name }) => format!("HEAD → {name} (no commits)").into(),
            None => "HEAD".into(),
        };
        let head_selected = matches!(
            (selection, repository.snapshot().and_then(|snapshot| snapshot.head_oid())),
            (Some(Selection::Commit(selected)), Some(head)) if selected == head
        );
        v_flex()
            .px_2()
            .gap_0p5()
            .child(
                ListItem::new("nav-working-changes")
                    .selected(selection == Some(Selection::Wip))
                    .child(
                        h_flex()
                            .w_full()
                            .gap_2()
                            .text_sm()
                            .child(Icon::new(gpui_kit::assets::IconName::FilePen).small())
                            .child(div().flex_1().child("Working Changes"))
                            .when(change_count > 0, |this| {
                                this.child(
                                    div()
                                        .px_1p5()
                                        .rounded_full()
                                        .bg(cx.theme().secondary)
                                        .text_xs()
                                        .child(change_count.to_string()),
                                )
                            }),
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.repository
                            .update(cx, |repository, cx| repository.select(Selection::Wip, cx));
                    })),
            )
            .child(
                ListItem::new("nav-head")
                    .selected(head_selected)
                    .child(
                        h_flex()
                            .w_full()
                            .gap_2()
                            .text_sm()
                            .child(
                                Icon::new(gpui_kit::assets::IconName::GitCommitHorizontal).small(),
                            )
                            .child(div().flex_1().min_w_0().truncate().child(head_label)),
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.repository
                            .update(cx, |repository, cx| repository.select_head(cx));
                    })),
            )
    }
}

fn render_pull_request_row(
    row: ListItem,
    leaf: &Leaf,
    draft: bool,
    checks: Option<CheckState>,
    cx: &App,
) -> ListItem {
    let icon = if draft {
        gpui_kit::assets::IconName::GitPullRequestDraft
    } else {
        gpui_kit::assets::IconName::GitPullRequest
    };
    row.child(
        h_flex()
            .w_full()
            .gap_1p5()
            .text_sm()
            .child(Icon::new(icon).small().text_color(if draft {
                cx.theme().muted_foreground
            } else {
                cx.theme().success
            }))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .child(leaf.label.clone()),
            )
            .when_some(checks, |this, checks| {
                this.child(check_icon(checks, cx).xsmall())
            }),
    )
}

fn render_tree_row(
    entry: &TreeEntry,
    leaves: &HashMap<SharedString, Leaf>,
    counts: &HashMap<SharedString, usize>,
    cx: &App,
) -> ListItem {
    let item = entry.item();
    let id = item.id.clone();
    let indent = px(8. + entry.depth() as f32 * 12.);
    let row = ListItem::new(keyed_id("branch-item", id.clone()))
        .pl(indent)
        .pr_2();
    if let Some(count) = counts.get(&id) {
        use gpui_kit::assets::IconName as Lucide;
        let icon = match id.as_ref() {
            SECTION_LOCAL => Some(Lucide::GitBranch),
            SECTION_REMOTE => Some(Lucide::Cloud),
            SECTION_TAGS => Some(Lucide::Tag),
            SECTION_STASHES => Some(Lucide::Archive),
            SECTION_SUBMODULES => Some(Lucide::Package),
            SECTION_WORKTREES => Some(Lucide::FolderTree),
            SECTION_PULLS => Some(Lucide::GitPullRequest),
            SECTION_ACTIONS => Some(Lucide::Workflow),
            SECTION_ISSUES => Some(Lucide::CircleDot),
            SECTION_GITHUB => Some(Lucide::Github),
            _ => None,
        };
        return row.child(
            h_flex()
                .w_full()
                .gap_1p5()
                .pt_2()
                .text_xs()
                .font_semibold()
                .text_color(cx.theme().muted_foreground)
                .when_some(icon, |this, icon| {
                    this.child(
                        Icon::new(icon)
                            .xsmall()
                            .text_color(cx.theme().muted_foreground),
                    )
                })
                .child(item.label.clone())
                .child(div().flex_1())
                .when(id.as_ref() != SECTION_GITHUB, |this| {
                    this.child(
                        div()
                            .px_1p5()
                            .rounded_full()
                            .bg(cx.theme().secondary)
                            .text_xs()
                            .font_normal()
                            .child(count.to_string()),
                    )
                }),
        );
    }
    if entry.is_folder() {
        return row.child(
            h_flex()
                .w_full()
                .gap_1p5()
                .text_sm()
                .child(
                    Icon::new(if entry.is_expanded() {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronRight
                    })
                    .xsmall()
                    .text_color(cx.theme().muted_foreground),
                )
                .child(div().min_w_0().truncate().child(item.label.clone())),
        );
    }
    // A remote with no fetched branches has neither children nor a leaf.
    let Some(leaf) = leaves.get(&id) else {
        return row.child(
            h_flex()
                .w_full()
                .gap_1p5()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child(Icon::new(gpui_kit::assets::IconName::Cloud).xsmall())
                .child(div().min_w_0().truncate().child(item.label.clone())),
        );
    };
    // The default branch gets a house, in the accent color, to stand out.
    let (icon, is_head, is_default) = match &leaf.kind {
        LeafKind::Local {
            is_head,
            is_default,
            ..
        } => (
            if *is_default {
                gpui_kit::assets::IconName::House
            } else {
                gpui_kit::assets::IconName::GitBranch
            },
            *is_head,
            *is_default,
        ),
        LeafKind::Remote { is_default, .. } => (
            if *is_default {
                gpui_kit::assets::IconName::House
            } else {
                gpui_kit::assets::IconName::Cloud
            },
            false,
            *is_default,
        ),
        LeafKind::Tag => (gpui_kit::assets::IconName::Tag, false, false),
        LeafKind::Stash { .. } => (gpui_kit::assets::IconName::Archive, false, false),
        LeafKind::Worktree { is_current, .. } => {
            (gpui_kit::assets::IconName::FolderTree, *is_current, false)
        }
        LeafKind::Submodule { state, .. } => {
            let state_text = match state {
                SubmoduleState::Uninitialized => Some("not initialized"),
                SubmoduleState::OutOfDate => Some("out of date"),
                SubmoduleState::Changed => Some("changes"),
                SubmoduleState::UpToDate => None,
            };
            return row.child(
                h_flex()
                    .w_full()
                    .gap_1p5()
                    .text_sm()
                    .child(
                        Icon::new(gpui_kit::assets::IconName::Package)
                            .small()
                            .text_color(cx.theme().muted_foreground),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(leaf.label.clone()),
                    )
                    .when_some(state_text, |this, state_text| {
                        this.child(
                            div()
                                .flex_none()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(state_text),
                        )
                    }),
            );
        }
        LeafKind::PullRequest { draft, checks, .. } => {
            return render_pull_request_row(row, leaf, *draft, *checks, cx);
        }
        LeafKind::WorkflowRun {
            state, workflow, ..
        } => {
            return row.child(
                h_flex()
                    .w_full()
                    .gap_1p5()
                    .text_sm()
                    .child(check_icon(*state, cx).small())
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(leaf.label.clone()),
                    )
                    .child(
                        div()
                            .flex_none()
                            .max_w(px(90.))
                            .truncate()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(workflow.clone()),
                    ),
            );
        }
        LeafKind::Issue { .. } => {
            return row.child(
                h_flex()
                    .w_full()
                    .gap_1p5()
                    .text_sm()
                    .child(
                        Icon::new(gpui_kit::assets::IconName::CircleDot)
                            .small()
                            .text_color(cx.theme().success),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(leaf.label.clone()),
                    ),
            );
        }
        LeafKind::GitHubSignIn => {
            return row.child(
                h_flex()
                    .w_full()
                    .gap_1p5()
                    .text_sm()
                    .text_color(cx.theme().primary)
                    .child(Icon::new(gpui_kit::assets::IconName::Github).small())
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(leaf.label.clone()),
                    ),
            );
        }
    };
    let tracking = match &leaf.kind {
        LeafKind::Local {
            ahead,
            behind,
            has_upstream: true,
            ..
        } if *ahead > 0 || *behind > 0 => {
            let mut text = String::new();
            if *ahead > 0 {
                text.push_str(&format!("↑{ahead}"));
            }
            if *behind > 0 {
                if !text.is_empty() {
                    text.push(' ');
                }
                text.push_str(&format!("↓{behind}"));
            }
            Some(text)
        }
        _ => None,
    };
    row.child(
        h_flex()
            .w_full()
            .gap_1p5()
            .text_sm()
            .child(Icon::new(icon).small().text_color(if is_default {
                cx.theme().primary
            } else {
                cx.theme().muted_foreground
            }))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .when(is_head, |this| this.font_semibold())
                    .child(leaf.label.clone()),
            )
            .when_some(tracking, |this, tracking| {
                this.child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(tracking),
                )
            })
            .when(is_head, |this| {
                this.child(
                    Icon::new(IconName::Check)
                        .xsmall()
                        .text_color(cx.theme().primary),
                )
            }),
    )
}

fn leaf_checkout_action(leaf: &Leaf) -> Option<Box<dyn Action>> {
    match &leaf.kind {
        LeafKind::Local { is_head: false, .. } => Some(Box::new(CheckoutBranch {
            name: leaf.name.clone(),
        })),
        LeafKind::Remote { remote, branch, .. } => Some(Box::new(CheckoutRemoteBranch {
            remote: remote.clone(),
            branch: branch.clone(),
        })),
        LeafKind::Tag => Some(Box::new(CheckoutCommit {
            oid: leaf.oid.to_string().into(),
        })),
        LeafKind::PullRequest { number, .. } => {
            Some(Box::new(CheckoutPullRequest { number: *number }))
        }
        LeafKind::GitHubSignIn => Some(Box::new(SignInToGitHub)),
        LeafKind::Submodule { path, state } => Some(if *state == SubmoduleState::Uninitialized {
            Box::new(UpdateSubmodule { path: path.clone() }) as Box<dyn Action>
        } else {
            Box::new(OpenRecentRepository {
                path: leaf.name.clone(),
            })
        }),
        LeafKind::Worktree {
            path,
            is_current: false,
            prunable: false,
            ..
        } => Some(Box::new(OpenRecentRepository { path: path.clone() })),
        _ => None,
    }
}

fn leaf_menu(
    leaf: &Leaf,
    head: Option<&SharedString>,
    head_has_commit: bool,
    has_github: bool,
    focus: FocusHandle,
    menu: PopupMenu,
) -> PopupMenu {
    let menu = menu.action_context(focus);
    let copy = Box::new(CopyText {
        text: leaf.name.clone(),
    });
    let branch_here = Box::new(NewBranchAt {
        reference: leaf.oid.to_string().into(),
        label: leaf.name.clone(),
    });
    let head_label = head.map_or("HEAD", |head| head.as_ref());
    let compare_label = format!("Compare with {head_label}");
    let compare = Box::new(CompareWithHead {
        oid: leaf.oid.to_string().into(),
    });
    let changes_label = format!("Changes on {head_label} since {}", leaf.name);
    // The tip the menu shows, so a branch that moves later doesn't change
    // what is compared.
    let changes = Box::new(CompareBranchChanges {
        base: leaf.oid.to_string().into(),
    });
    match &leaf.kind {
        LeafKind::Local { is_head, .. } => menu
            .menu_with_disabled(
                "Checkout",
                Box::new(CheckoutBranch {
                    name: leaf.name.clone(),
                }),
                *is_head,
            )
            .separator()
            .menu("Create Branch Here…", branch_here)
            .menu(
                "Rename…",
                Box::new(RenameBranchPrompt {
                    name: leaf.name.clone(),
                }),
            )
            .menu_with_disabled(
                "Delete…",
                Box::new(DeleteBranchPrompt {
                    name: leaf.name.clone(),
                }),
                *is_head,
            )
            .separator()
            .menu(
                "Push",
                Box::new(PushBranch {
                    name: leaf.name.clone(),
                }),
            )
            .menu(
                "Force Push with Lease…",
                Box::new(ForcePushBranch {
                    name: Some(leaf.name.clone()),
                }),
            )
            .when(has_github, |menu| {
                menu.menu(
                    "Create Pull Request…",
                    Box::new(CreatePullRequest {
                        branch: leaf.name.clone(),
                    }),
                )
            })
            .separator()
            .menu_with_disabled(
                format!(
                    "Merge {} into {}",
                    leaf.name,
                    head.map_or("HEAD", |head| head.as_ref())
                ),
                Box::new(MergeBranch {
                    name: leaf.name.clone(),
                }),
                *is_head,
            )
            .menu_with_disabled(
                format!(
                    "Rebase {} onto {}",
                    head.map_or("HEAD", |head| head.as_ref()),
                    leaf.name
                ),
                Box::new(RebaseOntoBranch {
                    name: leaf.name.clone(),
                }),
                *is_head || head.is_none(),
            )
            .menu_with_disabled(compare_label, compare, *is_head)
            .menu_with_disabled(changes_label, changes, !head_has_commit)
            .separator()
            .menu(
                "New Worktree…",
                Box::new(NewWorktree {
                    branch: leaf.name.clone(),
                }),
            )
            .menu("Copy Name", copy),
        LeafKind::Remote { remote, branch, .. } => menu
            .menu(
                "Checkout",
                Box::new(CheckoutRemoteBranch {
                    remote: remote.clone(),
                    branch: branch.clone(),
                }),
            )
            .separator()
            .menu("Create Branch Here…", branch_here)
            .menu(
                "Delete from Remote…",
                Box::new(DeleteRemoteBranchPrompt {
                    remote: remote.clone(),
                    branch: branch.clone(),
                }),
            )
            .separator()
            .menu(compare_label, compare)
            .menu_with_disabled(changes_label, changes, !head_has_commit)
            .menu("Copy Name", copy),
        LeafKind::Tag => menu
            .menu(
                "Checkout",
                Box::new(CheckoutCommit {
                    oid: leaf.oid.to_string().into(),
                }),
            )
            .menu("Create Branch Here…", branch_here)
            .separator()
            .menu(
                "Push Tag",
                Box::new(PushTag {
                    name: leaf.name.clone(),
                }),
            )
            .menu(
                "Delete…",
                Box::new(DeleteTagPrompt {
                    name: leaf.name.clone(),
                }),
            )
            .menu(
                "Delete from Remote…",
                Box::new(DeleteRemoteTagPrompt {
                    name: leaf.name.clone(),
                }),
            )
            .separator()
            .menu(compare_label, compare)
            .menu("Copy Name", copy),
        LeafKind::Stash { index } => {
            let at = |kind| {
                Box::new(StashAt {
                    index: *index,
                    kind,
                })
            };
            menu.menu("Apply", at(StashActionKind::Apply))
                .menu("Pop", at(StashActionKind::Pop))
                .menu("Drop…", at(StashActionKind::Drop))
                .separator()
                .menu("Copy Name", copy)
        }
        LeafKind::PullRequest { number, url, .. } => menu
            .menu(
                "Checkout",
                Box::new(CheckoutPullRequest { number: *number }),
            )
            .separator()
            .menu("Open on GitHub", Box::new(OpenUrl { url: url.clone() }))
            .menu("Copy Link", Box::new(CopyText { text: url.clone() })),
        LeafKind::WorkflowRun { id, state, url, .. } => {
            let control = |control| Box::new(ControlWorkflowRun { id: *id, control });
            let pending = *state == CheckState::Pending;
            menu.menu_with_disabled("Re-run All Jobs", control(RunControl::Rerun), pending)
                .menu_with_disabled(
                    "Re-run Failed Jobs",
                    control(RunControl::RerunFailed),
                    *state != CheckState::Failure,
                )
                .menu_with_disabled("Cancel Run", control(RunControl::Cancel), !pending)
                .separator()
                .menu("Open on GitHub", Box::new(OpenUrl { url: url.clone() }))
        }
        LeafKind::Issue { number, url } => menu
            .menu(
                "Create Branch…",
                Box::new(CreateBranchForIssue { number: *number }),
            )
            .separator()
            .menu("Open on GitHub", Box::new(OpenUrl { url: url.clone() }))
            .menu("Copy Link", Box::new(CopyText { text: url.clone() })),
        LeafKind::GitHubSignIn => menu.menu("Sign In to GitHub…", Box::new(SignInToGitHub)),
        LeafKind::Submodule { path, state } => menu
            .menu_with_disabled(
                "Open",
                Box::new(OpenRecentRepository {
                    path: leaf.name.clone(),
                }),
                *state == SubmoduleState::Uninitialized,
            )
            .menu("Update", Box::new(UpdateSubmodule { path: path.clone() }))
            .menu(
                "Reveal",
                Box::new(RevealPath {
                    path: leaf.name.clone(),
                }),
            )
            .separator()
            .menu("Copy Path", Box::new(CopyText { text: path.clone() })),
        LeafKind::Worktree {
            path,
            is_main,
            is_current,
            prunable,
        } => menu
            .menu_with_disabled(
                "Open",
                Box::new(OpenRecentRepository { path: path.clone() }),
                *is_current || *prunable,
            )
            .menu_with_disabled(
                "Reveal",
                Box::new(RevealPath { path: path.clone() }),
                *prunable,
            )
            .separator()
            .menu_with_disabled(
                "Remove…",
                Box::new(RemoveWorktreePrompt { path: path.clone() }),
                *is_main || *is_current,
            )
            .when(*prunable, |menu| {
                menu.menu("Prune", Box::new(PruneWorktrees))
            })
            .separator()
            .menu("Copy Path", Box::new(CopyText { text: path.clone() })),
    }
}

impl Render for Sidebar {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let leaves = self.leaves.clone();
        let menu_leaves = self.leaves.clone();
        let counts = self.counts.clone();
        let sidebar = cx.entity().downgrade();
        let focus = self.focus_handle.clone();
        let empty = leaves.is_empty() && !self.filter.read(cx).value().is_empty();
        let repository = self.repository.read(cx);
        let loading = repository.snapshot().is_none() && repository.load_error().is_none();
        let head_branch: Option<SharedString> = repository
            .snapshot()
            .and_then(|snapshot| snapshot.head_branch().map(|name| name.to_string().into()));
        let head_has_commit = repository
            .snapshot()
            .is_some_and(|snapshot| snapshot.head_oid().is_some());
        let has_github = self.github.read(cx).remote().is_some();
        v_flex()
            .id("sidebar")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(cx.theme().sidebar)
            .text_color(cx.theme().sidebar_foreground)
            .child(div().p_2().child(self.render_nav(cx)))
            .child(
                div().px_3().pb_2().child(
                    Input::new(&self.filter)
                        .small()
                        .prefix(Icon::new(IconName::Search).small())
                        .cleanable(true),
                ),
            )
            .when(loading, |this| {
                this.child(
                    v_flex().px_4().py_2().gap_3().children(
                        [0.5, 0.7, 0.6, 0.4, 0.65]
                            .into_iter()
                            .map(|width| Skeleton::new().h(px(12.)).w(gpui_kit::relative(width))),
                    ),
                )
            })
            .when(empty, |this| {
                this.child(
                    div()
                        .px_4()
                        .py_2()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child("No branches match"),
                )
            })
            .child(
                div().flex_1().min_h_0().px_1().child(
                    tree(&self.tree, move |_, entry, _, _, cx| {
                        let id = entry.item().id.clone();
                        let leaf = (!entry.is_folder())
                            .then(|| leaves.get(&id).cloned())
                            .flatten();
                        let sidebar = sidebar.clone();
                        let row = render_tree_row(entry, &leaves, &counts, cx);
                        let row = match leaf.as_ref().map(|leaf| &leaf.kind) {
                            Some(LeafKind::Local { .. }) => {
                                let name = leaf
                                    .as_ref()
                                    .map(|leaf| leaf.name.clone())
                                    .unwrap_or_default();
                                row.on_drag(
                                    DraggedBranch {
                                        name: name.clone(),
                                        remote: false,
                                    },
                                    drag_preview,
                                )
                                .drag_over::<DraggedBranch>(drop_target_style)
                                .on_drop(drop_on_branch(name))
                            }
                            Some(LeafKind::Remote { remote, branch, .. }) => row.on_drag(
                                DraggedBranch {
                                    name: format!("{remote}/{branch}").into(),
                                    remote: true,
                                },
                                drag_preview,
                            ),
                            _ => row,
                        };
                        row.when_some(leaf, |row, leaf| {
                            row.on_click(move |event: &ClickEvent, window, cx| {
                                if event.click_count() >= 2 {
                                    if let Some(action) = leaf_checkout_action(&leaf) {
                                        window.dispatch_action(action, cx);
                                    }
                                    return;
                                }
                                if matches!(leaf.kind, LeafKind::GitHubSignIn) {
                                    window.dispatch_action(Box::new(SignInToGitHub), cx);
                                    return;
                                }
                                sidebar
                                    .update(cx, |sidebar, cx| sidebar.activate_leaf(&id, cx))
                                    .log_err();
                            })
                        })
                    })
                    .context_menu(move |_, entry, menu, _, _| {
                        match menu_leaves.get(&entry.item().id) {
                            Some(leaf) if !entry.is_folder() => leaf_menu(
                                leaf,
                                head_branch.as_ref(),
                                head_has_commit,
                                has_github,
                                focus.clone(),
                                menu,
                            ),
                            _ => menu,
                        }
                    }),
                ),
            )
    }
}
