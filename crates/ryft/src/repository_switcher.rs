use std::path::{Path, PathBuf};

use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, IndexPath, Sizable as _, StyledExt as _, h_flex,
    list::{ListDelegate, ListItem, ListState},
    popover::PopoverState,
};
use gpui_kit::{
    App, Context, ParentElement as _, SharedString, Styled as _, Task, WeakEntity, Window, div,
    prelude::FluentBuilder as _,
};
use ryft_config::RecentRepository;

use crate::{
    ResultExt as _, keyed_id,
    workspace::{Workspace, workdir_label},
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RepositoryChoice {
    Recent {
        path: PathBuf,
        name: SharedString,
        location: SharedString,
        current: bool,
    },
    Open,
    Clone,
    Init,
}

impl RepositoryChoice {
    fn label(&self) -> SharedString {
        match self {
            RepositoryChoice::Recent { name, .. } => name.clone(),
            RepositoryChoice::Open => "Open Repository…".into(),
            RepositoryChoice::Clone => "Clone Repository…".into(),
            RepositoryChoice::Init => "New Repository…".into(),
        }
    }

    fn key(&self) -> SharedString {
        match self {
            RepositoryChoice::Recent { location, .. } => location.clone(),
            _ => self.label(),
        }
    }
}

pub fn repository_name(path: &Path) -> SharedString {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
        .into()
}

/// The title bar's searchable list of recent repositories.
pub struct RepositorySwitcher {
    workspace: WeakEntity<Workspace>,
    choices: Vec<RepositoryChoice>,
    matches: Vec<usize>,
    query: String,
    selected: Option<usize>,
    pub popover: Option<WeakEntity<PopoverState>>,
}

impl RepositorySwitcher {
    pub fn new(workspace: WeakEntity<Workspace>) -> Self {
        let mut switcher = Self {
            workspace,
            choices: Vec::new(),
            matches: Vec::new(),
            query: String::new(),
            selected: None,
            popover: None,
        };
        switcher.set_recents(&[], None);
        switcher
    }

    /// Missing folders are left out; the welcome screen offers to remove them.
    pub fn set_recents(&mut self, recents: &[RecentRepository], current: Option<&Path>) {
        let mut choices: Vec<RepositoryChoice> = recents
            .iter()
            .filter(|recent| recent.path.exists())
            .map(|recent| RepositoryChoice::Recent {
                name: repository_name(&recent.path),
                location: workdir_label(&recent.path).into(),
                current: Some(recent.path.as_path()) == current,
                path: recent.path.clone(),
            })
            .collect();
        choices.extend([
            RepositoryChoice::Open,
            RepositoryChoice::Clone,
            RepositoryChoice::Init,
        ]);
        self.choices = choices;
        self.apply_query();
    }

    fn apply_query(&mut self) {
        let query = self.query.to_lowercase();
        self.matches = self
            .choices
            .iter()
            .enumerate()
            .filter(|(_, choice)| match choice {
                RepositoryChoice::Recent { name, location, .. } => {
                    query.is_empty()
                        || name.to_lowercase().contains(&query)
                        || location.to_lowercase().contains(&query)
                }
                _ => true,
            })
            .map(|(ix, _)| ix)
            .collect();
        self.selected = self
            .selected
            .filter(|selected| *selected < self.matches.len());
    }
}

impl ListDelegate for RepositorySwitcher {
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
        let icon = match choice {
            RepositoryChoice::Recent { .. } => gpui_kit::assets::IconName::FolderGit2,
            RepositoryChoice::Open => gpui_kit::assets::IconName::FolderOpen,
            RepositoryChoice::Clone => gpui_kit::assets::IconName::CloudDownload,
            RepositoryChoice::Init => gpui_kit::assets::IconName::FolderPlus,
        };
        let (location, current) = match choice {
            RepositoryChoice::Recent {
                location, current, ..
            } => (Some(location.clone()), *current),
            _ => (None, false),
        };
        Some(
            ListItem::new(keyed_id("repository-choice", choice.key()))
                .selected(self.selected == Some(ix.row))
                .child(
                    h_flex()
                        .w_full()
                        .gap_2()
                        .text_sm()
                        .child(
                            Icon::new(icon)
                                .small()
                                .text_color(cx.theme().muted_foreground),
                        )
                        .child(
                            div()
                                .flex_none()
                                .when(current, |this| this.font_semibold())
                                .child(choice.label()),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .children(location),
                        )
                        .when(current, |this| {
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
                workspace.choose_repository(choice, window, cx)
            })
            .log_err();
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use gpui_kit::WeakEntity;
    use ryft_config::RecentRepository;

    use super::{RepositoryChoice, RepositorySwitcher};

    #[test]
    fn lists_existing_recents_then_actions_and_filters_by_name_or_path() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let alpha = directory.path().join("alpha");
        let beta = directory.path().join("beta");
        std::fs::create_dir_all(&alpha).expect("alpha");
        std::fs::create_dir_all(&beta).expect("beta");
        let recents = [
            RecentRepository {
                path: alpha.clone(),
                last_opened: 2,
            },
            RecentRepository {
                path: PathBuf::from("/nonexistent/ryft-missing"),
                last_opened: 1,
            },
            RecentRepository {
                path: beta.clone(),
                last_opened: 0,
            },
        ];
        let mut switcher = RepositorySwitcher::new(WeakEntity::new_invalid());
        switcher.set_recents(&recents, Some(&beta));
        let labels: Vec<_> = switcher
            .matches
            .iter()
            .map(|ix| switcher.choices[*ix].label().to_string())
            .collect();
        assert_eq!(
            labels,
            [
                "alpha",
                "beta",
                "Open Repository…",
                "Clone Repository…",
                "New Repository…"
            ]
        );
        assert!(matches!(
            &switcher.choices[1],
            RepositoryChoice::Recent { current: true, .. }
        ));

        switcher.query = "ALP".to_string();
        switcher.apply_query();
        let labels: Vec<_> = switcher
            .matches
            .iter()
            .map(|ix| switcher.choices[*ix].label().to_string())
            .collect();
        assert_eq!(
            labels,
            [
                "alpha",
                "Open Repository…",
                "Clone Repository…",
                "New Repository…"
            ]
        );
    }
}
