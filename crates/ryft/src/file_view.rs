use std::{ops::Range, sync::Arc};

use gpui_kit::component::{
    ActiveTheme as _, IconName, Selectable as _, Sizable as _, StyledExt as _,
    button::{Button, ButtonGroup, ButtonVariants as _},
    h_flex,
    list::ListItem,
    scroll::Scrollbar,
    spinner::Spinner,
    v_flex,
};
use gpui_kit::{
    App, AppContext as _, Context, Entity, FocusHandle, InteractiveElement as _, IntoElement,
    KeyBinding, ParentElement as _, Render, SharedString, StatefulInteractiveElement as _,
    Styled as _, Subscription, Task, UniformListScrollHandle, Window, div,
    prelude::FluentBuilder as _, px, uniform_list,
};
use ryft_git::{BlameLine, FileHistoryEntry, blame_file, file_history};

use crate::{
    ResultExt as _,
    graph_view::{avatar, relative_date},
    keyed_id,
    repository::{FileInspection, FileSource, OpenFile, Repository, Selection, short_sha},
};

const HISTORY_LIMIT: usize = 1000;
const BLAME_ROW_HEIGHT: f32 = 20.;

gpui_kit::actions!(ryft, [CloseFileView]);

pub fn init(cx: &mut App) {
    cx.bind_keys([KeyBinding::new("escape", CloseFileView, Some("FileView"))]);
}

enum Loaded {
    History(Arc<Vec<FileHistoryEntry>>),
    Blame(Arc<Vec<BlameLine>>),
}

enum Content {
    Loading,
    Ready(Loaded),
    Error(SharedString),
}

/// File History and Blame of one file, in the center pane.
pub struct FileView {
    repository: Entity<Repository>,
    focus_handle: FocusHandle,
    scroll: UniformListScrollHandle,
    /// The inspection, the refs fingerprint and, for blame, the working-tree
    /// status it was loaded for.
    loaded_for: Option<(FileInspection, u64, usize)>,
    content: Content,
    load_task: Task<()>,
    _subscription: Subscription,
}

impl FileView {
    pub fn new(repository: Entity<Repository>, cx: &mut Context<Self>) -> Self {
        let subscription = cx.observe(&repository, |this, _, cx| this.sync(cx));
        let mut view = Self {
            repository,
            focus_handle: cx.focus_handle().tab_stop(true),
            scroll: UniformListScrollHandle::new(),
            loaded_for: None,
            content: Content::Loading,
            load_task: Task::ready(()),
            _subscription: subscription,
        };
        view.sync(cx);
        view
    }

    pub fn focus_handle(&self) -> &FocusHandle {
        &self.focus_handle
    }

    fn sync(&mut self, cx: &mut Context<Self>) {
        let repository = self.repository.read(cx);
        let Some(inspection) = repository.inspection().cloned() else {
            self.loaded_for = None;
            return;
        };
        let fingerprint = repository
            .snapshot()
            .map_or(0, |snapshot| snapshot.refs_fingerprint);
        // Blame includes uncommitted lines, so it reloads with the working tree.
        let status = if inspection.blame {
            Arc::as_ptr(repository.status()) as usize
        } else {
            0
        };
        let key = (inspection.clone(), fingerprint, status);
        if self.loaded_for.as_ref() == Some(&key) {
            return;
        }
        let same_file = self
            .loaded_for
            .as_ref()
            .is_some_and(|(loaded, _, _)| *loaded == inspection);
        self.loaded_for = Some(key);
        if !same_file {
            self.content = Content::Loading;
        }
        let workdir = repository.workdir().to_path_buf();
        let task = cx.background_spawn(async move {
            if inspection.blame {
                blame_file(&workdir, &inspection.path).map(|lines| Loaded::Blame(Arc::new(lines)))
            } else {
                file_history(&workdir, &inspection.path, HISTORY_LIMIT)
                    .map(|commits| Loaded::History(Arc::new(commits)))
            }
        });
        self.load_task = cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.content = match result {
                    Ok(loaded) => Content::Ready(loaded),
                    Err(error) => Content::Error(error.to_string().into()),
                };
                cx.notify();
            })
            .log_err();
        });
        cx.notify();
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        self.repository
            .update(cx, |repository, cx| repository.inspect_file(None, cx));
    }

    fn set_blame(&mut self, blame: bool, cx: &mut Context<Self>) {
        let Some(mut inspection) = self.repository.read(cx).inspection().cloned() else {
            return;
        };
        inspection.blame = blame;
        self.repository.update(cx, |repository, cx| {
            repository.inspect_file(Some(inspection), cx)
        });
    }

    fn render_header(
        &self,
        inspection: &FileInspection,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        h_flex()
            .flex_none()
            .h_10()
            .px_2()
            .gap_2()
            .border_b_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().list_head)
            .child(
                Button::new("file-view-back")
                    .ghost()
                    .small()
                    .icon(IconName::ArrowLeft)
                    .tooltip("Back to graph")
                    .on_click(cx.listener(|this, _, _, cx| this.close(cx))),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_sm()
                    .font_family(cx.theme().mono_font_family.clone())
                    .child(inspection.path.clone()),
            )
            .child(
                ButtonGroup::new("file-view-mode")
                    .small()
                    .outline()
                    .child(
                        Button::new("file-view-history")
                            .label("History")
                            .selected(!inspection.blame),
                    )
                    .child(
                        Button::new("file-view-blame")
                            .label("Blame")
                            .selected(inspection.blame),
                    )
                    .on_click(cx.listener(|this, selected: &Vec<usize>, _, cx| {
                        this.set_blame(selected.first() == Some(&1), cx)
                    })),
            )
    }

    fn render_history(
        &self,
        entries: Arc<Vec<FileHistoryEntry>>,
        path: String,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        if entries.is_empty() {
            return div()
                .p_4()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child("No commits changed this file.")
                .into_any_element();
        }
        let repository = self.repository.clone();
        let selection = repository.read(cx).selection();
        let count = entries.len();
        div()
            .relative()
            .size_full()
            .child(
                uniform_list(
                    "file-history",
                    count,
                    move |range: Range<usize>, _, cx: &mut App| {
                        range
                            .filter_map(|ix| entries.get(ix))
                            .map(|entry| {
                                let commit = &entry.commit;
                                let oid = commit.oid;
                                let repository = repository.clone();
                                let entry_path = entry.path.clone();
                                let renamed =
                                    (entry.path != path).then(|| format!("as {}", entry.path));
                                ListItem::new(keyed_id("file-history-row", oid.to_string()))
                                    .selected(selection == Some(Selection::Commit(oid)))
                                    .h(px(28.))
                                    .px_3()
                                    .child(
                                        h_flex()
                                            .w_full()
                                            .gap_3()
                                            .text_sm()
                                            .child(
                                                h_flex()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .gap_2()
                                                    .child(
                                                        div()
                                                            .min_w_0()
                                                            .truncate()
                                                            .child(commit.summary.clone()),
                                                    )
                                                    .when_some(renamed, |this, renamed| {
                                                        this.child(
                                                            div()
                                                                .flex_none()
                                                                .text_xs()
                                                                .text_color(
                                                                    cx.theme().muted_foreground,
                                                                )
                                                                .child(renamed),
                                                        )
                                                    }),
                                            )
                                            .child(
                                                h_flex()
                                                    .w(px(170.))
                                                    .flex_none()
                                                    .gap_1p5()
                                                    .child(avatar(
                                                        &commit.author_name,
                                                        &commit.author_email,
                                                        px(16.),
                                                        cx,
                                                    ))
                                                    .child(
                                                        div()
                                                            .min_w_0()
                                                            .truncate()
                                                            .text_color(cx.theme().muted_foreground)
                                                            .child(commit.author_name.clone()),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .w(px(110.))
                                                    .flex_none()
                                                    .text_color(cx.theme().muted_foreground)
                                                    .child(relative_date(commit.author_time)),
                                            )
                                            .child(
                                                div()
                                                    .w(px(64.))
                                                    .flex_none()
                                                    .font_family(
                                                        cx.theme().mono_font_family.clone(),
                                                    )
                                                    .text_xs()
                                                    .text_color(cx.theme().muted_foreground)
                                                    .child(short_sha(oid)),
                                            ),
                                    )
                                    .on_click(move |_, _, cx| {
                                        let path = entry_path.clone();
                                        repository.update(cx, |repository, cx| {
                                            repository.select(Selection::Commit(oid), cx);
                                            repository.set_open_file(
                                                Some(OpenFile {
                                                    source: FileSource::Commit(oid),
                                                    path,
                                                    force: false,
                                                }),
                                                cx,
                                            );
                                        });
                                    })
                                    .into_any_element()
                            })
                            .collect()
                    },
                )
                .track_scroll(&self.scroll)
                .size_full(),
            )
            .child(Scrollbar::vertical(&self.scroll))
            .into_any_element()
    }

    fn render_blame(&self, lines: Arc<Vec<BlameLine>>) -> impl IntoElement {
        let repository = self.repository.clone();
        let count = lines.len();
        let digits = count.to_string().len().max(3) as f32;
        div()
            .relative()
            .size_full()
            .child(
                uniform_list(
                    "file-blame",
                    count,
                    move |range: Range<usize>, _, cx: &mut App| {
                        range
                            .filter_map(|ix| lines.get(ix).map(|line| (ix, line)))
                            .map(|(ix, line)| {
                                let oid = line.oid;
                                let repository = repository.clone();
                                let annotation = line.starts_block.then(|| {
                                    let row = h_flex()
                                        .id(keyed_id("blame-commit", ix.to_string()))
                                        .w_full()
                                        .gap_2();
                                    if oid.is_zero() {
                                        return row.child("Not committed yet");
                                    }
                                    row.cursor_pointer()
                                        .child(
                                            div()
                                                .flex_none()
                                                .font_family(cx.theme().mono_font_family.clone())
                                                .text_color(cx.theme().link)
                                                .child(short_sha(oid)),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .truncate()
                                                .child(line.summary.clone()),
                                        )
                                        .child(
                                            div()
                                                .flex_none()
                                                .text_color(cx.theme().muted_foreground)
                                                .child(format!(
                                                    "{} · {}",
                                                    line.author_name,
                                                    relative_date(line.author_time)
                                                )),
                                        )
                                        .on_click(move |_, _, cx| {
                                            repository.update(cx, |repository, cx| {
                                                repository.select(Selection::Commit(oid), cx)
                                            })
                                        })
                                });
                                h_flex()
                                    .h(px(BLAME_ROW_HEIGHT))
                                    .text_xs()
                                    .when(line.starts_block && ix > 0, |this| {
                                        this.border_t_1().border_color(cx.theme().border)
                                    })
                                    .child(
                                        div()
                                            .w(px(340.))
                                            .flex_none()
                                            .h_full()
                                            .px_2()
                                            .flex()
                                            .items_center()
                                            .bg(cx.theme().muted)
                                            .text_color(cx.theme().muted_foreground)
                                            .children(annotation),
                                    )
                                    .child(
                                        div()
                                            .w(px(digits * 8. + 16.))
                                            .flex_none()
                                            .px_2()
                                            .text_right()
                                            .font_family(cx.theme().mono_font_family.clone())
                                            .text_color(cx.theme().muted_foreground)
                                            .child((ix + 1).to_string()),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .truncate()
                                            .font_family(cx.theme().mono_font_family.clone())
                                            .child(line.text.clone()),
                                    )
                                    .into_any_element()
                            })
                            .collect()
                    },
                )
                .track_scroll(&self.scroll)
                .size_full(),
            )
            .child(Scrollbar::vertical(&self.scroll))
            .into_any_element()
    }
}

impl Render for FileView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(inspection) = self.repository.read(cx).inspection().cloned() else {
            return div().into_any_element();
        };
        let centered = || v_flex().size_full().items_center().justify_center().gap_3();
        let body = match &self.content {
            Content::Loading => centered().child(Spinner::new()).into_any_element(),
            Content::Error(message) => centered()
                .child(div().font_semibold().child("Couldn't load this file"))
                .child(
                    div()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child(message.clone()),
                )
                .into_any_element(),
            Content::Ready(Loaded::History(entries)) => self
                .render_history(entries.clone(), inspection.path.clone(), cx)
                .into_any_element(),
            Content::Ready(Loaded::Blame(lines)) => {
                self.render_blame(lines.clone()).into_any_element()
            }
        };
        v_flex()
            .id("file-view")
            .key_context("FileView")
            .track_focus(&self.focus_handle)
            .size_full()
            .min_w_0()
            .bg(cx.theme().background)
            .on_action(cx.listener(|this, _: &CloseFileView, _, cx| this.close(cx)))
            .child(self.render_header(&inspection, cx))
            .child(div().flex_1().min_h_0().child(body))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use gpui_kit::{
        AppContext as _, TestAppContext,
        test::{TestAppContextExt as _, TestWindowExt as _},
    };
    use ryft_git::test_support::TestRepo;

    use crate::{
        keyed_id,
        repository::{FileSource, OpenFile, Selection},
        workspace::tests::{init_test_app, open_workspace},
    };

    #[gpui_kit::test]
    async fn file_history_lists_commits_and_opens_their_diff(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let config_dir = tempfile::tempdir().unwrap();
        cx.update(|cx| init_test_app(config_dir.path(), cx));
        let repo = TestRepo::new().unwrap();
        repo.write("a.txt", "one\n").unwrap();
        let first = repo.commit_all("Add a").unwrap();
        repo.write("b.txt", "other\n").unwrap();
        let unrelated = repo.commit_all("Add b").unwrap();
        repo.write("a.txt", "one\ntwo\n").unwrap();
        let second = repo.commit_all("Change a").unwrap();

        let (handle, workspace) = open_workspace(&repo, cx);
        let timeout = Duration::from_secs(30);
        cx.wait_for(handle, timeout, |window, _| {
            window
                .try_find(keyed_id("commit-row", second.to_string()))
                .is_some()
        })
        .await;
        cx.update_window(handle, |_, window, cx| {
            window.dispatch_action(
                Box::new(crate::InspectFile {
                    path: "a.txt".into(),
                    blame: false,
                }),
                cx,
            )
        })
        .unwrap();
        cx.wait_for(handle, timeout, |window, _| {
            window
                .try_find(keyed_id("file-history-row", first.to_string()))
                .is_some()
        })
        .await;
        let listed = cx
            .update_window(handle, |_, window, _| {
                [second, unrelated].map(|oid| {
                    window
                        .try_find(keyed_id("file-history-row", oid.to_string()))
                        .is_some()
                })
            })
            .unwrap();
        assert_eq!(listed, [true, false]);

        cx.update_window(handle, |_, window, cx| {
            window.click(keyed_id("file-history-row", first.to_string()), cx)
        })
        .unwrap();
        let repository = cx.update(|cx| workspace.read(cx).repository().cloned().unwrap());
        cx.wait_for(handle, timeout, |_, cx| {
            let repository = repository.read(cx);
            repository.selection() == Some(Selection::Commit(first))
                && repository.open_file()
                    == Some(&OpenFile {
                        source: FileSource::Commit(first),
                        path: "a.txt".into(),
                        force: false,
                    })
        })
        .await;
        // Closing the diff returns to the file history.
        cx.update(|cx| repository.update(cx, |repository, cx| repository.set_open_file(None, cx)));
        cx.wait_for(handle, timeout, |window, _| {
            window.try_find("file-view-back").is_some()
        })
        .await;
    }

    #[gpui_kit::test]
    async fn history_rows_before_a_rename_open_the_old_path(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let config_dir = tempfile::tempdir().unwrap();
        cx.update(|cx| init_test_app(config_dir.path(), cx));
        let repo = TestRepo::new().unwrap();
        let body: String = (1..=20).map(|ix| format!("line {ix}\n")).collect();
        repo.write("a.txt", &body).unwrap();
        repo.commit_all("Add a").unwrap();
        repo.write("a.txt", &format!("{body}line 21\n")).unwrap();
        let before_rename = repo.commit_all("Change a").unwrap();
        repo.git(&["mv", "a.txt", "b.txt"]).unwrap();
        let renamed = repo.commit_all("Rename a to b").unwrap();

        let (handle, workspace) = open_workspace(&repo, cx);
        let timeout = Duration::from_secs(30);
        cx.wait_for(handle, timeout, |window, _| {
            window
                .try_find(keyed_id("commit-row", renamed.to_string()))
                .is_some()
        })
        .await;
        cx.update_window(handle, |_, window, cx| {
            window.dispatch_action(
                Box::new(crate::InspectFile {
                    path: "b.txt".into(),
                    blame: false,
                }),
                cx,
            )
        })
        .unwrap();
        cx.wait_for(handle, timeout, |window, _| {
            window
                .try_find(keyed_id("file-history-row", before_rename.to_string()))
                .is_some()
        })
        .await;
        cx.update_window(handle, |_, window, cx| {
            window.click(keyed_id("file-history-row", before_rename.to_string()), cx)
        })
        .unwrap();
        let repository = cx.update(|cx| workspace.read(cx).repository().cloned().unwrap());
        cx.wait_for(handle, timeout, |_, cx| {
            repository.read(cx).open_file()
                == Some(&OpenFile {
                    source: FileSource::Commit(before_rename),
                    path: "a.txt".into(),
                    force: false,
                })
        })
        .await;
    }
}
