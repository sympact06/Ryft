use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IconName, Sizable as _, WindowExt as _,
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

/// The HEAD `range` was loaded from: its newest commit. An edit planned from
/// `range` is refused once HEAD moved past it.
pub fn range_head(range: &EditRange) -> Oid {
    range.commits.last().map_or(range.base, |commit| commit.oid)
}

#[cfg(test)]
mod tests {
    use gpui_kit::{AppContext as _, TestAppContext};
    use ryft_git::{Oid, RangeCommit, RebaseAction};

    use super::RebaseEditor;

    fn commit(byte: u8, summary: &str) -> RangeCommit {
        RangeCommit {
            oid: Oid::from_bytes(&[byte; 20]).unwrap(),
            summary: summary.into(),
            message: format!("{summary}\n"),
            parent_count: 1,
        }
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
