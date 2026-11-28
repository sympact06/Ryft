use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Sizable as _, StyledExt as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    dialog::{DialogClose, DialogFooter},
    h_flex,
    input::{Input, InputState},
    v_flex,
};
use gpui_kit::{
    App, AppContext as _, Context, Entity, IntoElement, ParentElement as _, Render, SharedString,
    Styled as _, Subscription, Window, div, prelude::FluentBuilder as _, px,
};
use ryft_git::{Operation, RemoteInfo};

use crate::{
    dialogs::{self, Confirmation},
    keyed_id,
    repository::Repository,
    workspace::AppServices,
};

struct RemoteRow {
    name: String,
    url: Entity<InputState>,
}

/// Remotes and identity of the open repository.
pub struct RepositorySettingsView {
    repository: Entity<Repository>,
    remotes: Vec<RemoteInfo>,
    rows: Vec<RemoteRow>,
    new_name: Entity<InputState>,
    new_url: Entity<InputState>,
    error: Option<SharedString>,
    _subscriptions: Vec<Subscription>,
}

impl RepositorySettingsView {
    pub fn new(
        repository: Entity<Repository>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let new_name = cx.new(|cx| InputState::new(window, cx).placeholder("Name"));
        let new_url = cx.new(|cx| InputState::new(window, cx).placeholder("URL"));
        let subscriptions = vec![cx.observe_in(&repository, window, |this, _, window, cx| {
            this.sync_remotes(window, cx)
        })];
        let mut view = Self {
            repository,
            remotes: Vec::new(),
            rows: Vec::new(),
            new_name,
            new_url,
            error: None,
            _subscriptions: subscriptions,
        };
        view.sync_remotes(window, cx);
        view
    }

    /// Rebuilds the URL inputs only when the remotes themselves change, so
    /// unsaved edits survive unrelated refreshes.
    fn sync_remotes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let remotes = self
            .repository
            .read(cx)
            .snapshot()
            .map(|snapshot| snapshot.remotes.clone())
            .unwrap_or_default();
        if remotes == self.remotes {
            return;
        }
        self.rows = remotes
            .iter()
            .map(|remote| {
                let url = remote.url.clone();
                RemoteRow {
                    name: remote.name.clone(),
                    url: cx.new(|cx| InputState::new(window, cx).default_value(url)),
                }
            })
            .collect();
        self.remotes = remotes;
        cx.notify();
    }

    fn run(&self, operation: Operation, cx: &mut App) {
        self.repository
            .update(cx, |repository, cx| repository.run(operation, cx));
    }

    fn save_url(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(row) = self.rows.get(ix) else {
            return;
        };
        let url = row.url.read(cx).value().trim().to_string();
        if url.is_empty() {
            self.error = Some(format!("Enter a URL for {}.", row.name).into());
            cx.notify();
            return;
        }
        self.error = None;
        self.run(
            Operation::SetRemoteUrl {
                name: row.name.clone(),
                url,
            },
            cx,
        );
    }

    fn add_remote(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.new_name.read(cx).value().trim().to_string();
        let url = self.new_url.read(cx).value().trim().to_string();
        let error = if name.is_empty() || url.is_empty() {
            Some("Enter a name and a URL.".to_string())
        } else if !ryft_git::branch_name_is_valid(&name) {
            Some(format!("“{name}” isn't a valid remote name."))
        } else if self.remotes.iter().any(|remote| remote.name == name) {
            Some(format!("A remote named {name} already exists."))
        } else {
            None
        };
        self.error = error.map(SharedString::from);
        if self.error.is_none() {
            self.run(Operation::AddRemote { name, url }, cx);
            for input in [&self.new_name, &self.new_url] {
                input.update(cx, |input, cx| input.set_value("", window, cx));
            }
        }
        cx.notify();
    }
}

impl Render for RepositorySettingsView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let heading = |label: &'static str| {
            div()
                .text_xs()
                .font_semibold()
                .text_color(cx.theme().muted_foreground)
                .child(label)
        };
        let snapshot = self.repository.read(cx).snapshot().cloned();
        let repository_identity: SharedString = snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.identity.as_ref())
            .map_or_else(
                || "(not set)".into(),
                |identity| format!("{} <{}>", identity.name, identity.email).into(),
            );
        let profile = AppServices::global(cx).active_profile().clone();
        let mismatch = snapshot
            .as_ref()
            .is_some_and(|snapshot| crate::profile::identity_mismatch(snapshot, &profile));
        let repository = self.repository.clone();
        v_flex()
            .gap_4()
            .child(
                v_flex()
                    .gap_2()
                    .child(heading("REMOTES"))
                    .when(self.rows.is_empty(), |this| {
                        this.child(
                            div()
                                .text_sm()
                                .text_color(cx.theme().muted_foreground)
                                .child("No remotes"),
                        )
                    })
                    .children(self.rows.iter().enumerate().map(|(ix, row)| {
                        let name = row.name.clone();
                        let remove_repository = self.repository.clone();
                        h_flex()
                            .gap_2()
                            .child(
                                div()
                                    .w(px(90.))
                                    .flex_none()
                                    .truncate()
                                    .text_sm()
                                    .child(name.clone()),
                            )
                            .child(div().flex_1().min_w_0().child(Input::new(&row.url).small()))
                            .child(
                                Button::new(keyed_id("remote-save", name.clone()))
                                    .outline()
                                    .small()
                                    .label("Save")
                                    .on_click(
                                        cx.listener(move |this, _, _, cx| this.save_url(ix, cx)),
                                    ),
                            )
                            .child(
                                Button::new(keyed_id("remote-remove", name.clone()))
                                    .ghost()
                                    .small()
                                    .label("Remove…")
                                    .on_click(move |_, window, cx| {
                                        dialogs::confirm_operation(
                                            remove_repository.clone(),
                                            Confirmation::new(
                                                format!("Remove remote {name}?"),
                                                "Remove",
                                            )
                                            .danger()
                                            .description(
                                                "Its remote-tracking branches are deleted too.",
                                            ),
                                            Operation::RemoveRemote { name: name.clone() },
                                            window,
                                            cx,
                                        )
                                    }),
                            )
                    }))
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                div()
                                    .w(px(90.))
                                    .flex_none()
                                    .child(Input::new(&self.new_name).small()),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(Input::new(&self.new_url).small()),
                            )
                            .child(
                                Button::new("remote-add")
                                    .primary()
                                    .small()
                                    .label("Add Remote")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.add_remote(window, cx)
                                    })),
                            ),
                    )
                    .when_some(self.error.clone(), |this, error| {
                        this.child(div().text_xs().text_color(cx.theme().danger).child(error))
                    }),
            )
            .child(
                v_flex()
                    .gap_2()
                    .child(heading("IDENTITY"))
                    .child(
                        h_flex()
                            .gap_2()
                            .text_sm()
                            .child(
                                div()
                                    .w(px(150.))
                                    .text_color(cx.theme().muted_foreground)
                                    .child("Repository commits as"),
                            )
                            .child(repository_identity),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .text_sm()
                            .child(
                                div()
                                    .w(px(150.))
                                    .text_color(cx.theme().muted_foreground)
                                    .child(format!("Profile “{}”", profile.name)),
                            )
                            .child(format!(
                                "{} <{}>",
                                profile.author_name, profile.author_email
                            )),
                    )
                    .child(
                        h_flex().child(
                            Button::new("repository-apply-identity")
                                .outline()
                                .small()
                                .label("Apply to Repository")
                                .disabled(!mismatch)
                                .on_click(move |_, window, cx| {
                                    dialogs::confirm_apply_identity(repository.clone(), window, cx)
                                }),
                        ),
                    ),
            )
    }
}

pub fn open_repository_settings(repository: Entity<Repository>, window: &mut Window, cx: &mut App) {
    crate::telemetry::view_opened(ryft_telemetry::event::View::RepositorySettings, cx);
    let title: SharedString = format!("{} Settings", repository.read(cx).name()).into();
    let view = cx.new(|cx| RepositorySettingsView::new(repository, window, cx));
    window.open_dialog(cx, move |dialog, _, _| {
        dialog
            .title(title.clone())
            .w(px(620.))
            .child(view.clone())
            .footer(
                DialogFooter::new().child(
                    DialogClose::new().child(
                        Button::new("repository-settings-done")
                            .outline()
                            .label("Done"),
                    ),
                ),
            )
    });
}
