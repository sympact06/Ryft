use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Textarea, TextareaState},
    menu::{DropdownMenu as _, PopupMenuItem},
    v_flex,
};
use gpui_kit::{
    App, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, SharedString, StatefulInteractiveElement as _, Styled as _, Window,
    div, prelude::FluentBuilder as _, px,
};
use ryft_git::{EditRange, Oid, Operation, RangeCommit, RebaseAction, RebaseEntry, edit_entries};

use crate::{
    ResultExt as _,
    dialogs::dialog_buttons,
    git_helpers::helper_commands,
    keyed_id,
    repository::{Repository, short_sha},
    workspace::AppServices,
};

const ACTIONS: [(RebaseAction, &str); 5] = [
    (RebaseAction::Pick, "Pick"),
    (RebaseAction::Reword, "Reword"),
    (RebaseAction::Squash, "Squash"),
    (RebaseAction::Fixup, "Fixup"),
    (RebaseAction::Drop, "Drop"),
];

fn action_label(action: RebaseAction) -> &'static str {
    ACTIONS
        .iter()
        .find(|(candidate, _)| *candidate == action)
        .map_or("Pick", |(_, label)| label)
}

struct RebaseRow {
    oid: Oid,
    summary: String,
    action: RebaseAction,
    message: Entity<TextareaState>,
}

/// The plan for an interactive rebase of the commits after `base`, oldest first.
pub struct RebaseEditor {
    base: Oid,
    /// The HEAD the plan was built from: its newest commit.
    head: Oid,
    rows: Vec<RebaseRow>,
}

impl RebaseEditor {
    pub fn new(
        base: Oid,
        commits: Vec<RangeCommit>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let head = commits.last().map_or(base, |commit| commit.oid);
        let rows = commits
            .into_iter()
            .map(|commit| {
                let message = commit.message.trim_end().to_string();
                RebaseRow {
                    oid: commit.oid,
                    summary: commit.summary,
                    action: RebaseAction::Pick,
                    message: cx.new(|cx| {
                        TextareaState::new(window, cx)
                            .auto_grow(3, 10)
                            .default_value(message)
                    }),
                }
            })
            .collect();
        Self { base, head, rows }
    }

    fn set_action(&mut self, ix: usize, action: RebaseAction, cx: &mut Context<Self>) {
        if let Some(row) = self.rows.get_mut(ix) {
            row.action = action;
            cx.notify();
        }
    }

    fn focus_message(&self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(row) = self.rows.get(ix) {
            row.message
                .update(cx, |message, cx| message.focus(window, cx));
        }
    }

    fn move_row(&mut self, ix: usize, up: bool, cx: &mut Context<Self>) {
        let target = if up { ix.checked_sub(1) } else { Some(ix + 1) };
        if let Some(target) = target.filter(|target| *target < self.rows.len()) {
            self.rows.swap(ix, target);
            cx.notify();
        }
    }

    pub fn validation_error(&self) -> Option<&'static str> {
        match self
            .rows
            .iter()
            .find(|row| row.action != RebaseAction::Drop)
            .map(|row| row.action)
        {
            None => Some("Keep at least one commit."),
            Some(RebaseAction::Squash | RebaseAction::Fixup) => {
                Some("The first kept commit can't be squashed or fixed up into an earlier one.")
            }
            Some(_) => None,
        }
    }

    pub fn entries(&self, cx: &App) -> Vec<RebaseEntry> {
        self.rows
            .iter()
            .map(|row| RebaseEntry {
                action: row.action,
                oid: row.oid,
                summary: row.summary.clone(),
                new_message: (row.action == RebaseAction::Reword)
                    .then(|| row.message.read(cx).value().to_string()),
            })
            .collect()
    }
}

impl Render for RebaseEditor {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let editor = cx.entity().downgrade();
        let count = self.rows.len();
        v_flex()
            .gap_1()
            .children(self.rows.iter().enumerate().map(|(ix, row)| {
                let key = row.oid.to_string();
                let current = row.action;
                let menu_editor = editor.clone();
                let dropped = row.action == RebaseAction::Drop;
                v_flex()
                    .gap_1()
                    .py_1()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                Button::new(keyed_id("rebase-action", key.clone()))
                                    .outline()
                                    .xsmall()
                                    .w(px(84.))
                                    .label(action_label(current))
                                    .dropdown_caret(true)
                                    .dropdown_menu(move |menu, _, _| {
                                        ACTIONS.iter().fold(menu, |menu, (action, label)| {
                                            let editor = menu_editor.clone();
                                            let action = *action;
                                            menu.item(
                                                PopupMenuItem::new(*label)
                                                    .checked(action == current)
                                                    .on_click(move |_, window, cx| {
                                                        editor
                                                            .update(cx, |editor, cx| {
                                                                editor.set_action(ix, action, cx);
                                                                if action == RebaseAction::Reword {
                                                                    editor.focus_message(
                                                                        ix, window, cx,
                                                                    );
                                                                }
                                                            })
                                                            .log_err();
                                                    }),
                                            )
                                        })
                                    }),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .text_xs()
                                    .font_family(cx.theme().mono_font_family.clone())
                                    .text_color(cx.theme().muted_foreground)
                                    .child(short_sha(row.oid)),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_sm()
                                    .when(dropped, |this| {
                                        this.line_through().text_color(cx.theme().muted_foreground)
                                    })
                                    .child(row.summary.clone()),
                            )
                            .child(
                                Button::new(keyed_id("rebase-up", key.clone()))
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::ChevronUp)
                                    .disabled(ix == 0)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.move_row(ix, true, cx)
                                    })),
                            )
                            .child(
                                Button::new(keyed_id("rebase-down", key))
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::ChevronDown)
                                    .disabled(ix + 1 >= count)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.move_row(ix, false, cx)
                                    })),
                            ),
                    )
                    .when(current == RebaseAction::Reword, |this| {
                        this.child(div().pl(px(92.)).child(Textarea::new(&row.message)))
                    })
            }))
            .when_some(self.validation_error(), |this, error| {
                this.child(
                    div()
                        .pt_2()
                        .text_xs()
                        .text_color(cx.theme().danger)
                        .child(error),
                )
            })
    }
}

/// Opens the interactive rebase plan for the commits after `base`.
pub fn open_rebase_editor(
    repository: Entity<Repository>,
    base: Oid,
    commits: Vec<RangeCommit>,
    window: &mut Window,
    cx: &mut App,
) {
    crate::telemetry::view_opened(ryft_telemetry::event::View::InteractiveRebase, cx);
    let editor = cx.new(|cx| RebaseEditor::new(base, commits, window, cx));
    let title: SharedString = format!("Interactive Rebase onto {}", short_sha(base)).into();
    window.open_dialog(cx, move |dialog, _, cx| {
        let ok_editor = editor.clone();
        let repository = repository.clone();
        dialog
            .title(title.clone())
            .w(px(720.))
            .child(
                div()
                    .id("rebase-rows")
                    .max_h(px(460.))
                    .overflow_y_scroll()
                    .child(
                        div()
                            .pb_2()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child("Oldest commit first. Squash and Fixup fold a commit into the one above it."),
                    )
                    .child(editor.clone()),
            )
            .footer(dialog_buttons("Start Rebase"))
            .on_ok(move |_, _, cx| {
                let editor = ok_editor.read(cx);
                if editor.validation_error().is_some() {
                    return false;
                }
                let Some(program) = AppServices::global(cx).helper_program.clone() else {
                    return false;
                };
                let operation = Operation::InteractiveRebase {
                    base: editor.base,
                    head: editor.head,
                    entries: editor.entries(cx),
                    helpers: helper_commands(&program),
                };
                repository.update(cx, |repository, cx| repository.run(operation, cx));
                true
            })
    });
}

/// Opens a dialog that rewrites the message of `target`, one of the commits of
/// `range`.
pub fn open_reword_dialog(
    repository: Entity<Repository>,
    range: EditRange,
    target: Oid,
    published: bool,
    window: &mut Window,
    cx: &mut App,
) {
    let message = range
        .commits
        .iter()
        .find(|commit| commit.oid == target)
        .map(|commit| commit.message.trim_end().to_string())
        .unwrap_or_default();
    let editor = cx.new(|cx| {
        TextareaState::new(window, cx)
            .auto_grow(3, 10)
            .default_value(message)
    });
    let title: SharedString = format!("Reword {}", short_sha(target)).into();
    window.open_dialog(cx, move |dialog, _, cx| {
        let ok_editor = editor.clone();
        let repository = repository.clone();
        let range = range.clone();
        dialog
            .title(title.clone())
            .w(px(560.))
            .when(published, |dialog| {
                dialog.child(
                    div()
                        .pb_2()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child("These commits were already pushed, so the branch will need a force push."),
                )
            })
            .child(Textarea::new(&editor))
            .footer(dialog_buttons("Reword"))
            .on_ok(move |_, _, cx| {
                let message = ok_editor.read(cx).value().to_string();
                if message.trim().is_empty() {
                    return false;
                }
                let Some(program) = AppServices::global(cx).helper_program.clone() else {
                    return false;
                };
                let operation = Operation::InteractiveRebase {
                    base: range.base,
                    head: range_head(&range),
                    entries: edit_entries(&range, target, RebaseAction::Reword, Some(message)),
                    helpers: helper_commands(&program),
                };
                repository.update(cx, |repository, cx| repository.run(operation, cx));
                true
            })
    });
}

/// A commit being dragged to another place in the Reorder dialog.
#[derive(Clone)]
struct DraggedCommit {
    ix: usize,
    summary: SharedString,
}

impl Render for DraggedCommit {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        h_flex()
            .h(px(24.))
            .max_w(px(360.))
            .px_2()
            .rounded(theme.radius)
            .border_1()
            .border_color(theme.drag_border)
            .bg(theme.background)
            .text_sm()
            .child(div().truncate().child(self.summary.clone()))
    }
}

/// A new order for the commits of an edit range, shown newest first like the
/// graph.
pub struct ReorderEditor {
    base: Oid,
    head: Oid,
    /// Newest first; `bool` marks the commits the user chose to reorder.
    rows: Vec<(RangeCommit, bool)>,
    original: Vec<Oid>,
}

impl ReorderEditor {
    pub fn new(range: EditRange, targets: &[Oid]) -> Self {
        let head = range_head(&range);
        let rows: Vec<_> = range
            .commits
            .into_iter()
            .rev()
            .map(|commit| {
                let marked = targets.contains(&commit.oid);
                (commit, marked)
            })
            .collect();
        let original = rows.iter().map(|(commit, _)| commit.oid).collect();
        Self {
            base: range.base,
            head,
            rows,
            original,
        }
    }

    /// Moves the row at `from` to `to`, shifting the rows between.
    fn move_row(&mut self, from: usize, to: usize, cx: &mut Context<Self>) {
        if from != to && from < self.rows.len() && to < self.rows.len() {
            let row = self.rows.remove(from);
            self.rows.insert(to, row);
            cx.notify();
        }
    }

    fn changed(&self) -> bool {
        self.rows
            .iter()
            .map(|(commit, _)| commit.oid)
            .ne(self.original.iter().copied())
    }

    /// The rebase plan, oldest first, that picks every commit in the new order.
    pub fn entries(&self) -> Vec<RebaseEntry> {
        self.rows
            .iter()
            .rev()
            .map(|(commit, _)| RebaseEntry {
                action: RebaseAction::Pick,
                oid: commit.oid,
                summary: commit.summary.clone(),
                new_message: None,
            })
            .collect()
    }
}

impl Render for ReorderEditor {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let count = self.rows.len();
        v_flex()
            .gap_0p5()
            .children(self.rows.iter().enumerate().map(|(ix, (commit, marked))| {
                let key = commit.oid.to_string();
                let summary: SharedString = commit.summary.clone().into();
                h_flex()
                    .id(keyed_id("reorder-row", key.clone()))
                    .h(px(32.))
                    .px_2()
                    .gap_2()
                    .rounded(cx.theme().radius)
                    .border_1()
                    .border_color(gpui_kit::transparent_black())
                    .when(*marked, |this| {
                        this.bg(cx.theme().list_active)
                            .border_color(cx.theme().list_active_border)
                    })
                    .cursor_grab()
                    .on_drag(
                        DraggedCommit {
                            ix,
                            summary: summary.clone(),
                        },
                        |dragged, _, _, cx| cx.new(|_| dragged.clone()),
                    )
                    .drag_over::<DraggedCommit>(|style, _, _, cx| style.bg(cx.theme().drop_target))
                    .on_drop(cx.listener(move |this, dragged: &DraggedCommit, _, cx| {
                        this.move_row(dragged.ix, ix, cx)
                    }))
                    .child(
                        Icon::new(gpui_kit::assets::IconName::GripVertical)
                            .small()
                            .text_color(cx.theme().muted_foreground),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_xs()
                            .font_family(cx.theme().mono_font_family.clone())
                            .text_color(cx.theme().muted_foreground)
                            .child(short_sha(commit.oid)),
                    )
                    .child(div().flex_1().min_w_0().truncate().text_sm().child(summary))
                    .child(
                        Button::new(keyed_id("reorder-up", key.clone()))
                            .ghost()
                            .xsmall()
                            .icon(IconName::ChevronUp)
                            .tooltip("Move Up")
                            .disabled(ix == 0)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.move_row(ix, ix.saturating_sub(1), cx)
                            })),
                    )
                    .child(
                        Button::new(keyed_id("reorder-down", key))
                            .ghost()
                            .xsmall()
                            .icon(IconName::ChevronDown)
                            .tooltip("Move Down")
                            .disabled(ix + 1 >= count)
                            .on_click(
                                cx.listener(move |this, _, _, cx| this.move_row(ix, ix + 1, cx)),
                            ),
                    )
            }))
    }
}

/// Opens the Reorder dialog for the commits of `range`, with `targets`, the
/// commits the user chose, highlighted.
pub fn open_reorder_dialog(
    repository: Entity<Repository>,
    range: EditRange,
    targets: Vec<Oid>,
    published: bool,
    window: &mut Window,
    cx: &mut App,
) {
    let title: SharedString = if targets.len() == 1 {
        "Reorder Commit".into()
    } else {
        format!("Reorder {} Commits", targets.len()).into()
    };
    let editor = cx.new(|_| ReorderEditor::new(range, &targets));
    window.open_dialog(cx, move |dialog, _, cx| {
        let ok_editor = editor.clone();
        let repository = repository.clone();
        dialog
            .title(title.clone())
            .w(px(640.))
            .child(
                div()
                    .pb_2()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child("Newest commit first. Drag a commit, or use its arrows, to move it.")
                    .when(published, |this| {
                        this.child(
                            " These commits were already pushed, so the branch will need a force push.",
                        )
                    }),
            )
            .child(
                div()
                    .id("reorder-rows")
                    .max_h(px(460.))
                    .overflow_y_scroll()
                    .child(editor.clone()),
            )
            .footer(dialog_buttons("Reorder"))
            .on_ok(move |_, _, cx| {
                let editor = ok_editor.read(cx);
                if !editor.changed() {
                    return true;
                }
                let Some(program) = AppServices::global(cx).helper_program.clone() else {
                    return false;
                };
                let operation = Operation::InteractiveRebase {
                    base: editor.base,
                    head: editor.head,
                    entries: editor.entries(),
                    helpers: helper_commands(&program),
                };
                repository.update(cx, |repository, cx| repository.run(operation, cx));
                true
            })
    });
}

/// The HEAD `range` was loaded from: its newest commit. An edit planned from
/// `range` is refused once HEAD moved past it.
pub fn range_head(range: &EditRange) -> Oid {
    range.commits.last().map_or(range.base, |commit| commit.oid)
}

#[cfg(test)]
mod tests {
    use gpui_kit::{AppContext as _, TestAppContext};
    use ryft_git::{EditRange, Oid, RangeCommit, RebaseAction};

    use super::{RebaseEditor, ReorderEditor};

    fn commit(byte: u8, summary: &str) -> RangeCommit {
        RangeCommit {
            oid: Oid::from_bytes(&[byte; 20]).unwrap(),
            summary: summary.into(),
            message: format!("{summary}\n"),
            parent_count: 1,
        }
    }

    #[gpui_kit::test]
    fn reorder_moves_rows_and_plans_oldest_first(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let window = cx.add_empty_window();
        let range = EditRange {
            base: Oid::from_bytes(&[9; 20]).unwrap(),
            commits: vec![commit(1, "One"), commit(2, "Two"), commit(3, "Three")],
        };
        let editor = window.update(|_, cx| cx.new(|_| ReorderEditor::new(range, &[])));
        window.update(|_, cx| {
            editor.update(cx, |editor, cx| {
                assert!(!editor.changed());
                // Rows are newest first: drag Three below One.
                editor.move_row(0, 2, cx);
                assert!(editor.changed());
                let order: Vec<_> = editor
                    .entries()
                    .into_iter()
                    .map(|entry| (entry.summary, entry.action))
                    .collect();
                assert_eq!(
                    order,
                    vec![
                        ("Three".to_string(), RebaseAction::Pick),
                        ("One".to_string(), RebaseAction::Pick),
                        ("Two".to_string(), RebaseAction::Pick),
                    ]
                );
                editor.move_row(2, 0, cx);
                assert!(!editor.changed());
            })
        });
    }

    #[gpui_kit::test]
    fn plans_are_validated_and_keep_row_order(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let window = cx.add_empty_window();
        let editor = window.update(|window, cx| {
            cx.new(|cx| {
                RebaseEditor::new(
                    Oid::from_bytes(&[9; 20]).unwrap(),
                    vec![commit(1, "One"), commit(2, "Two"), commit(3, "Three")],
                    window,
                    cx,
                )
            })
        });
        window.update(|_, cx| {
            editor.update(cx, |editor, cx| {
                assert_eq!(editor.validation_error(), None);
                editor.set_action(0, RebaseAction::Squash, cx);
                assert!(editor.validation_error().is_some());
                editor.move_row(2, true, cx);
                editor.move_row(1, true, cx);
                assert_eq!(editor.validation_error(), None);
                for ix in 0..3 {
                    editor.set_action(ix, RebaseAction::Drop, cx);
                }
                assert_eq!(editor.validation_error(), Some("Keep at least one commit."));
                editor.set_action(1, RebaseAction::Reword, cx);
                let entries = editor.entries(cx);
                let order: Vec<_> = entries.iter().map(|entry| entry.summary.as_str()).collect();
                assert_eq!(order, vec!["Three", "One", "Two"]);
                assert_eq!(entries[1].new_message.as_deref(), Some("One"));
                assert_eq!(entries[0].new_message, None);
            })
        });
    }
}
