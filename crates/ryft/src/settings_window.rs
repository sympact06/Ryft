use std::{cell::Cell, collections::HashMap, path::PathBuf, rc::Rc};

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Selectable as _, Sizable as _, StyledExt as _,
    TitleBar, WindowExt as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Input, InputEvent, InputState},
    kbd::Kbd,
    notification::Notification,
    scroll::Scrollbar,
    spinner::Spinner,
    switch::Switch,
    v_flex,
};
use gpui_kit::{
    AnyElement, AnyWindowHandle, App, AppContext as _, Context, Div, ElementId, Entity,
    FocusHandle, Global, InteractiveElement as _, IntoElement, ParentElement as _,
    PathPromptOptions, Point, Render, ScrollHandle, SharedString, StatefulInteractiveElement as _,
    Styled as _, Subscription, Task, TestSupportExt as _, WeakEntity, Window, WindowBounds,
    WindowOptions, div, prelude::FluentBuilder as _, px, rems, size,
};
use ryft_config::{DiffInlineHighlight, DiffLayout, HttpsAccount, Profile, SecretKey};
use ryft_telemetry::event::View;

use crate::{
    ResultExt as _, cli_install,
    dialogs::{self, Confirmation, dialog_buttons, focus_once},
    github, keyed_id,
    profile::{self, find_profile, update_profile},
    shortcuts,
    signing_view::SigningSetup,
    theme::{LANE_COLORS, lane_color},
    ui,
    updater::{self, UpdateStatus, Updater},
    workspace::{AppServices, choose_git_executable, redetect_git, workdir_label},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingsPage {
    General,
    Appearance,
    Git,
    Profiles,
    CommandLine,
    Shortcuts,
}

const PAGES: [SettingsPage; 6] = [
    SettingsPage::General,
    SettingsPage::Appearance,
    SettingsPage::Git,
    SettingsPage::Profiles,
    SettingsPage::CommandLine,
    SettingsPage::Shortcuts,
];

impl SettingsPage {
    fn telemetry_view(self) -> View {
        match self {
            SettingsPage::General => View::SettingsGeneral,
            SettingsPage::Appearance => View::SettingsAppearance,
            SettingsPage::Git => View::SettingsGit,
            SettingsPage::Profiles => View::SettingsProfiles,
            // Reported as General until the website's allowlist knows a
            // view for this page; it rejects batches with unknown values.
            SettingsPage::CommandLine => View::SettingsGeneral,
            SettingsPage::Shortcuts => View::SettingsShortcuts,
        }
    }

    fn key(self) -> &'static str {
        match self {
            SettingsPage::General => "general",
            SettingsPage::Appearance => "appearance",
            SettingsPage::Git => "git",
            SettingsPage::Profiles => "profiles",
            SettingsPage::CommandLine => "command-line",
            SettingsPage::Shortcuts => "shortcuts",
        }
    }

    fn title(self) -> &'static str {
        match self {
            SettingsPage::General => "General",
            SettingsPage::Appearance => "Appearance",
            SettingsPage::Git => "Git",
            SettingsPage::Profiles => "Profiles",
            SettingsPage::CommandLine => "Command Line",
            SettingsPage::Shortcuts => "Shortcuts",
        }
    }

    fn description(self) -> &'static str {
        match self {
            SettingsPage::General => "Preferences that apply across Ryft, regardless of profile.",
            SettingsPage::Appearance => "Theme, text size, diffs and the commit graph.",
            SettingsPage::Git => "Defaults for Git operations across your repositories.",
            SettingsPage::Profiles => "Keep commit identities and credentials separate.",
            SettingsPage::CommandLine => {
                "The ryft command, and coding agents that commit and push through it."
            }
            SettingsPage::Shortcuts => "Shortcuts are grouped by where they work.",
        }
    }

    fn icon(self) -> IconName {
        match self {
            SettingsPage::General => IconName::Settings,
            SettingsPage::Appearance => IconName::Palette,
            SettingsPage::Git => IconName::GitBranch,
            SettingsPage::Profiles => IconName::Users,
            SettingsPage::CommandLine => IconName::SquareTerminal,
            SettingsPage::Shortcuts => IconName::Keyboard,
        }
    }
}

#[derive(Default)]
struct SettingsWindow(Option<(AnyWindowHandle, WeakEntity<SettingsView>)>);

impl Global for SettingsWindow {}

/// Opens the settings window on `page`, or brings the open one forward.
pub fn open_settings(page: SettingsPage, cx: &mut App) {
    if let Some((handle, view)) = cx
        .try_global::<SettingsWindow>()
        .and_then(|settings| settings.0.clone())
    {
        let activated = handle.update(cx, |_, window, cx| {
            window.activate_window();
            view.update(cx, |view, cx| view.set_page(page, cx))
        });
        if matches!(activated, Ok(Ok(()))) {
            return;
        }
    }
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::centered(size(px(900.), px(640.)), cx)),
        window_min_size: Some(size(px(760.), px(520.))),
        app_id: Some("dev.ryft.Ryft".into()),
        ..TitleBar::window_options()
    };
    match gpui_kit::open_window(options, cx, |window, cx| {
        cx.new(|cx| SettingsView::new(page, window, cx))
    }) {
        Ok((handle, view)) => cx.set_global(SettingsWindow(Some((handle, view.downgrade())))),
        Err(error) => tracing::error!("couldn't open the settings window: {error}"),
    }
}

pub struct SettingsView {
    page: SettingsPage,
    focus: FocusHandle,
    content_scroll: ScrollHandle,
    profiles: Entity<ProfilesEditor>,
    default_branch: Entity<InputState>,
    terminal_app: Entity<InputState>,
    branch_error: Option<SharedString>,
    _subscriptions: Vec<Subscription>,
}

impl SettingsView {
    pub fn new(page: SettingsPage, window: &mut Window, cx: &mut Context<Self>) -> Self {
        crate::telemetry::view_opened(page.telemetry_view(), cx);
        if page == SettingsPage::CommandLine {
            refresh_command_line(cx);
        }
        window.set_window_title("Ryft Settings");
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        let profiles = cx.new(|cx| ProfilesEditor::new(window, cx));
        let branch = AppServices::global(cx).settings.default_branch_name.clone();
        let default_branch = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("main")
                .default_value(branch)
        });
        let terminal = AppServices::global(cx)
            .settings
            .terminal_app
            .clone()
            .unwrap_or_default();
        let terminal_app = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(if cfg!(target_os = "macos") {
                    "Terminal"
                } else if cfg!(target_os = "windows") {
                    "Windows Terminal"
                } else {
                    "x-terminal-emulator"
                })
                .default_value(terminal)
        });
        Self {
            page,
            focus,
            content_scroll: ScrollHandle::new(),
            profiles,
            _subscriptions: vec![
                cx.on_release(|_, cx| cx.set_global(SettingsWindow::default())),
                cx.observe_global::<AppServices>(|_, cx| cx.notify()),
                cx.observe_global::<Updater>(|_, cx| cx.notify()),
                cx.subscribe_in(
                    &default_branch,
                    window,
                    |this, input, event: &InputEvent, _, cx| {
                        if matches!(event, InputEvent::Blur | InputEvent::PressEnter { .. }) {
                            let name = input.read(cx).value().to_string();
                            this.branch_error = ui::apply_default_branch(&name, cx);
                            cx.notify();
                        }
                    },
                ),
                cx.subscribe_in(
                    &terminal_app,
                    window,
                    |_, input, event: &InputEvent, _, cx| {
                        if matches!(event, InputEvent::Blur | InputEvent::PressEnter { .. }) {
                            let app = input.read(cx).value().trim().to_string();
                            let app = (!app.is_empty()).then_some(app);
                            if AppServices::global(cx).settings.terminal_app != app {
                                AppServices::update_settings(cx, |settings| {
                                    settings.terminal_app = app
                                });
                            }
                        }
                    },
                ),
            ],
            default_branch,
            terminal_app,
            branch_error: None,
        }
    }

    pub fn page(&self) -> SettingsPage {
        self.page
    }

    fn set_page(&mut self, page: SettingsPage, cx: &mut Context<Self>) {
        if self.page != page {
            crate::telemetry::view_opened(page.telemetry_view(), cx);
            if page == SettingsPage::CommandLine {
                refresh_command_line(cx);
            }
            self.page = page;
            self.content_scroll.set_offset(Point::default());
            cx.notify();
        }
    }

    fn render_nav(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        h_flex()
            .w_full()
            .flex_none()
            .justify_center()
            .gap_2()
            .px_4()
            .py_2()
            .border_b_1()
            .border_color(theme.border)
            .children(PAGES.map(|page| {
                Button::new(keyed_id("settings-nav", page.key()))
                    .ghost()
                    .selected(page == self.page)
                    .icon(page.icon())
                    .label(page.title())
                    .on_click(cx.listener(move |this, _, _, cx| this.set_page(page, cx)))
            }))
    }

    fn render_footer(cx: &App) -> impl IntoElement {
        let theme = cx.theme();
        h_flex()
            .flex_none()
            .w_full()
            .justify_between()
            .px_6()
            .py_1()
            .border_t_1()
            .border_color(theme.border)
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(concat!("Ryft ", env!("CARGO_PKG_VERSION"))),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("settings-about")
                            .ghost()
                            .small()
                            .label("About Ryft…")
                            .on_click(|_, _, cx| crate::about::open_about(cx)),
                    )
                    .child(
                        Button::new("settings-whats-new")
                            .ghost()
                            .small()
                            .label("What's New…")
                            .on_click(|_, _, cx| crate::whats_new::open_whats_new(cx)),
                    ),
            )
    }

    fn render_general(&self, cx: &mut Context<Self>) -> AnyElement {
        let settings = &AppServices::global(cx).settings;
        let (fetch_on_open, auto_fetch) = (settings.fetch_on_open, settings.auto_fetch_minutes);
        let updates = cx
            .try_global::<Updater>()
            .map(|updater| updates_section(updater.status(), settings.check_for_updates, cx));
        let privacy = privacy_section(settings.telemetry, cx);
        let account = AppServices::global(cx)
            .state
            .ryft_account
            .clone()
            .map(|account| {
                section(
                    "settings-ryft-account",
                    "Ryft account",
                    vec![ui::setting_row(
                        account.name.clone(),
                        Some(format!("@{} · Closed beta", account.login).into()),
                        Button::new("settings-ryft-sign-out")
                            .ghost()
                            .small()
                            .label("Sign Out")
                            .on_click(|_, window, cx| {
                                window.dispatch_action(Box::new(crate::SignOutOfRyft), cx)
                            }),
                        cx,
                    )],
                    cx,
                )
            });
        v_flex()
            .gap_2()
            .children(account)
            .children(updates)
            .child(privacy)
            .child(section(
                "settings-repositories",
                "Repositories",
                vec![
                    ui::setting_row(
                        "Fetch when opening a repository",
                        None,
                        Switch::new("settings-fetch-on-open")
                            .checked(fetch_on_open)
                            .on_change(|checked: &bool, _, cx| {
                                let checked = *checked;
                                AppServices::update_settings(cx, |settings| {
                                    settings.fetch_on_open = checked
                                })
                            }),
                        cx,
                    ),
                    ui::setting_row(
                        "Fetch in the background",
                        Some("Keeps remote branches and pull requests current.".into()),
                        ui::segmented(
                            "settings-auto-fetch",
                            &[
                                (0, "0", "Off"),
                                (5, "5", "5 min"),
                                (15, "15", "15 min"),
                                (30, "30", "30 min"),
                                (60, "60", "1 hour"),
                            ],
                            auto_fetch,
                            |minutes, _, cx| {
                                AppServices::update_settings(cx, |settings| {
                                    settings.auto_fetch_minutes = minutes
                                })
                            },
                        ),
                        cx,
                    ),
                ],
                cx,
            ))
            .child(section(
                "settings-setup",
                "Setup",
                vec![ui::setting_row(
                    "Setup assistant",
                    Some("Walk through identity, GitHub, keys and preferences again.".into()),
                    Button::new("settings-run-setup")
                        .outline()
                        .small()
                        .label("Run Setup Again…")
                        .on_click(|_, window, cx| {
                            window.dispatch_action(Box::new(crate::ShowOnboarding), cx)
                        }),
                    cx,
                )],
                cx,
            ))
            .into_any_element()
    }

    fn render_appearance(&self, cx: &mut Context<Self>) -> AnyElement {
        let settings = AppServices::global(cx).settings.clone();
        v_flex()
            .gap_2()
            .child(section(
                "settings-theme",
                "Interface",
                vec![
                    div()
                        .py_2()
                        .child(ui::theme_tiles(
                            settings.appearance,
                            |appearance, window, cx| {
                                ui::apply_appearance(appearance, Some(window), cx)
                            },
                            cx,
                        ))
                        .into_any_element(),
                    ui::setting_row(
                        "Text size",
                        None,
                        ui::text_size_control(settings.ui_font_size, |size, window, cx| {
                            ui::apply_text_size(size, Some(window), cx)
                        }),
                        cx,
                    ),
                ],
                cx,
            ))
            .child(section(
                "settings-diffs",
                "Diffs",
                vec![
                    ui::setting_row(
                        "Layout",
                        None,
                        ui::segmented(
                            "settings-diff-layout",
                            &[
                                (DiffLayout::Unified, "unified", "Unified"),
                                (DiffLayout::Split, "split", "Split"),
                            ],
                            settings.diff_layout,
                            |layout, _, cx| {
                                AppServices::update_settings(cx, |settings| {
                                    settings.diff_layout = layout
                                })
                            },
                        ),
                        cx,
                    ),
                    ui::setting_row(
                        "Wrap long lines",
                        None,
                        Switch::new("settings-diff-wrap")
                            .checked(settings.diff_wrap)
                            .on_change(|checked: &bool, _, cx| {
                                let checked = *checked;
                                AppServices::update_settings(cx, |settings| {
                                    settings.diff_wrap = checked
                                })
                            }),
                        cx,
                    ),
                    ui::setting_row(
                        "Ignore whitespace",
                        Some("Hide changes that only add or remove spaces.".into()),
                        Switch::new("settings-diff-ignore-whitespace")
                            .checked(settings.diff_ignore_whitespace)
                            .on_change(|checked: &bool, _, cx| {
                                let checked = *checked;
                                AppServices::update_settings(cx, |settings| {
                                    settings.diff_ignore_whitespace = checked
                                })
                            }),
                        cx,
                    ),
                    ui::setting_row(
                        "Highlight changes within lines",
                        None,
                        ui::segmented(
                            "settings-diff-inline",
                            &[
                                (DiffInlineHighlight::Words, "words", "Words"),
                                (DiffInlineHighlight::Characters, "characters", "Characters"),
                                (DiffInlineHighlight::Off, "off", "Off"),
                            ],
                            settings.diff_inline_highlight,
                            |highlight, _, cx| {
                                AppServices::update_settings(cx, |settings| {
                                    settings.diff_inline_highlight = highlight
                                })
                            },
                        ),
                        cx,
                    ),
                ],
                cx,
            ))
            .child(section(
                "settings-graph",
                "Commit graph",
                vec![ui::setting_row(
                    "Show remote branches",
                    Some("Include commits that are only on remote-tracking branches.".into()),
                    Switch::new("settings-show-remote-branches")
                        .checked(settings.show_remote_branches)
                        .on_change(|checked: &bool, _, cx| {
                            let checked = *checked;
                            AppServices::update_settings(cx, |settings| {
                                settings.show_remote_branches = checked
                            })
                        }),
                    cx,
                )],
                cx,
            ))
            .into_any_element()
    }

    fn render_git(&self, cx: &mut Context<Self>) -> AnyElement {
        let services = AppServices::global(cx);
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let status = match (&services.git, &services.git_error) {
            (Some(git), _) => h_flex()
                .gap_2()
                .child(
                    Icon::new(IconName::CircleCheck)
                        .small()
                        .text_color(theme.success),
                )
                .child(
                    v_flex()
                        .min_w_0()
                        .child(div().text_sm().child(format!("Git {}", git.version())))
                        .child(
                            div()
                                .text_xs()
                                .text_color(muted)
                                .truncate()
                                .child(git.program().display().to_string()),
                        ),
                ),
            (None, Some(error)) => h_flex()
                .gap_2()
                .child(
                    Icon::new(IconName::CircleX)
                        .small()
                        .text_color(theme.danger),
                )
                .child(
                    div()
                        .min_w_0()
                        .text_sm()
                        .text_color(theme.danger)
                        .child(error.clone()),
                ),
            (None, None) => h_flex()
                .gap_2()
                .child(Spinner::new().small())
                .child(div().text_sm().child("Looking for Git…")),
        };
        let executable = services.settings.git_executable.clone();
        let executable_label: SharedString = executable.as_ref().map_or_else(
            || "From your login shell's PATH".into(),
            |path| path.display().to_string().into(),
        );
        let pull_mode = services.settings.pull_mode;
        let branch_error = self.branch_error.clone();
        let danger = theme.danger;
        v_flex()
            .gap_2()
            .child(section(
                "settings-git",
                "Installation",
                vec![
                    h_flex()
                        .w_full()
                        .justify_between()
                        .gap_4()
                        .py_2()
                        .child(status.flex_1().min_w_0())
                        .child(
                            Button::new("settings-git-redetect")
                                .outline()
                                .small()
                                .label("Re-detect")
                                .on_click(|_, _, cx| redetect_git(cx)),
                        )
                        .into_any_element(),
                    ui::setting_row(
                        "Executable",
                        Some(executable_label),
                        h_flex()
                            .gap_2()
                            .child(
                                Button::new("settings-git-choose")
                                    .outline()
                                    .small()
                                    .label("Choose…")
                                    .on_click(|_, _, cx| choose_git_executable(cx)),
                            )
                            .child(
                                Button::new("settings-git-path")
                                    .ghost()
                                    .small()
                                    .label("Use PATH")
                                    .disabled(executable.is_none())
                                    .on_click(|_, _, cx| {
                                        AppServices::update_settings(cx, |settings| {
                                            settings.git_executable = None
                                        });
                                        redetect_git(cx);
                                    }),
                            ),
                        cx,
                    ),
                ],
                cx,
            ))
            .child(section(
                "settings-git-defaults",
                "Defaults",
                vec![
                    ui::setting_row(
                        "Default branch name",
                        Some(
                            "The first branch of repositories created with New Repository.".into(),
                        ),
                        v_flex()
                            .w(px(200.))
                            .gap_1()
                            .child(
                                Input::new(&self.default_branch)
                                    .id("settings-default-branch")
                                    .small(),
                            )
                            .when_some(branch_error, |this, error| {
                                this.child(div().text_xs().text_color(danger).child(error))
                            }),
                        cx,
                    ),
                    ui::setting_row(
                        "Hash algorithm",
                        Some(
                            "How new repositories name commits. Pick SHA-256 only to publish to a remote created as SHA-256; Git can't push between the two."
                                .into(),
                        ),
                        ui::segmented(
                            "settings-new-repository-hash",
                            &ui::HASH_ALGORITHM_OPTIONS,
                            AppServices::global(cx).settings.new_repository_hash,
                            |hash, _, cx| {
                                AppServices::update_settings(cx, |settings| {
                                    settings.new_repository_hash = hash
                                })
                            },
                        ),
                        cx,
                    ),
                    ui::setting_row(
                        "Pull",
                        Some(ui::pull_mode_explanation(pull_mode).into()),
                        ui::segmented(
                            "settings-pull-mode",
                            &ui::PULL_MODE_OPTIONS,
                            pull_mode,
                            |mode, _, cx| {
                                AppServices::update_settings(cx, |settings| {
                                    settings.pull_mode = mode
                                })
                            },
                        ),
                        cx,
                    ),
                ],
                cx,
            ))
            .child(section(
                "settings-git-tools",
                "Tools",
                vec![ui::setting_row(
                    "Terminal",
                    Some(
                        if cfg!(target_os = "macos") {
                            "The app Open in Terminal uses, such as Terminal, iTerm or Ghostty"
                        } else {
                            "The program Open in Terminal starts in the folder"
                        }
                        .into(),
                    ),
                    div().w(px(200.)).child(
                        Input::new(&self.terminal_app)
                            .id("settings-terminal-app")
                            .small(),
                    ),
                    cx,
                )],
                cx,
            ))
            .into_any_element()
    }

    fn render_shortcuts(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        v_flex()
            .gap_2()
            .children(shortcuts::sections().into_iter().map(|group| {
                let rows = group
                    .entries
                    .iter()
                    .map(|(label, action)| {
                        let key = match Kbd::binding_for_action(&**action, group.context, window) {
                            Some(kbd) => kbd.into_any_element(),
                            None => div()
                                .text_sm()
                                .text_color(muted)
                                .child("—")
                                .into_any_element(),
                        };
                        ui::setting_row(*label, None, key, cx)
                    })
                    .collect();
                section(
                    keyed_id("settings-shortcuts", group.title),
                    group.title,
                    rows,
                    cx,
                )
            }))
            .into_any_element()
    }
}

fn section(id: impl Into<ElementId>, title: &'static str, rows: Vec<AnyElement>, cx: &App) -> Div {
    let border = cx.theme().border;
    h_flex()
        .w_full()
        .items_start()
        .gap_4()
        .pt_2()
        .border_t_1()
        .border_color(border)
        .child(
            div()
                .w(rems(11.))
                .flex_none()
                .py_2()
                .font_semibold()
                .child(title),
        )
        .child(
            v_flex()
                .id(id)
                .flex_1()
                .min_w_0()
                .children(rows.into_iter().enumerate().map(|(index, row)| {
                    div()
                        .when(index > 0, |row| row.border_t_1().border_color(border))
                        .child(row)
                })),
        )
}

fn updates_section(status: &UpdateStatus, check_for_updates: bool, cx: &App) -> AnyElement {
    let check_now = || {
        Button::new("settings-check-now")
            .outline()
            .small()
            .label("Check Now")
            .disabled(matches!(
                status,
                UpdateStatus::Checking
                    | UpdateStatus::Downloading { .. }
                    | UpdateStatus::Installing { .. }
            ))
            .on_click(|_, window, cx| window.dispatch_action(Box::new(crate::CheckForUpdates), cx))
    };
    let control = match status {
        UpdateStatus::Ready { .. } => Button::new("settings-restart-update")
            .primary()
            .small()
            .label("Restart to Update")
            .on_click(|_, window, cx| window.dispatch_action(Box::new(crate::RestartToUpdate), cx))
            .into_any_element(),
        UpdateStatus::Available { release_url, .. } => {
            let release_url = release_url.clone();
            h_flex()
                .gap_2()
                .child(
                    Button::new("settings-view-release")
                        .ghost()
                        .small()
                        .label("View Release")
                        .on_click(move |_, _, cx| cx.open_url(&release_url)),
                )
                .child(check_now())
                .into_any_element()
        }
        _ => check_now().into_any_element(),
    };
    section(
        "settings-updates",
        "Updates",
        vec![
            ui::setting_row(
                "Check for updates automatically",
                Some("Looks for new releases every 6 hours.".into()),
                Switch::new("settings-check-updates")
                    .checked(check_for_updates)
                    .on_change(|checked: &bool, _, cx| {
                        let checked = *checked;
                        AppServices::update_settings(cx, |settings| {
                            settings.check_for_updates = checked
                        })
                    }),
                cx,
            ),
            ui::setting_row(
                format!("Ryft {}", env!("CARGO_PKG_VERSION")),
                Some(updater::status_text(status)),
                control,
                cx,
            ),
        ],
        cx,
    )
    .into_any_element()
}

/// What Settings knows about the `ryft` command, checked in the background
/// because reading the login shell's PATH takes a moment.
#[derive(Default)]
struct CommandLineSetup {
    state: Option<cli_install::CliState>,
    path: Option<std::ffi::OsString>,
    checking: bool,
    /// Lists the agents Ryft didn't find on this computer too.
    show_all_agents: bool,
    _task: Option<Task<()>>,
}

impl Global for CommandLineSetup {}

fn home_directory() -> PathBuf {
    std::env::home_dir().unwrap_or_default()
}

fn refresh_command_line(cx: &mut App) {
    if cx.default_global::<CommandLineSetup>().checking {
        return;
    }
    cx.global_mut::<CommandLineSetup>().checking = true;
    let task = cx.spawn(async move |cx| {
        let (path, state) = cx
            .background_executor()
            .spawn(async move {
                let path = cli_install::search_path();
                let state = cli_install::check(path.as_ref(), &home_directory());
                (path, state)
            })
            .await;
        cx.update(|cx| {
            let setup = cx.global_mut::<CommandLineSetup>();
            setup.state = Some(state);
            setup.path = path;
            setup.checking = false;
            cx.refresh_windows();
        });
    });
    cx.global_mut::<CommandLineSetup>()._task = Some(task);
}

/// Runs `work` off the main thread, then shows its message in `window` and
/// checks the command again.
fn run_setup(
    window: &mut Window,
    cx: &mut App,
    work: impl FnOnce(Option<std::ffi::OsString>) -> Result<String, String> + Send + 'static,
) {
    let handle = window.window_handle();
    let path = cx.default_global::<CommandLineSetup>().path.clone();
    cx.spawn(async move |cx| {
        let result = cx
            .background_executor()
            .spawn(async move { work(path) })
            .await;
        cx.update(|cx| {
            handle
                .update(cx, |_, window, cx| {
                    let notification = match result {
                        Ok(message) => Notification::success(message),
                        Err(message) => Notification::error(message).autohide(false),
                    };
                    window.push_notification(notification, cx);
                })
                .log_err();
            refresh_command_line(cx);
        });
    })
    .detach();
}

fn command_line_page(cx: &mut Context<SettingsView>) -> AnyElement {
    let settings = AppServices::global(cx).settings.clone();
    let setup = cx.default_global::<CommandLineSetup>();
    let state = setup.state.clone();
    let checking = setup.checking;
    v_flex()
        .gap_2()
        .child(command_card(
            state.as_ref(),
            checking,
            settings.ask_terminal_commands,
            cx,
        ))
        .child(agents_card(
            state.as_ref(),
            settings.allow_agents,
            settings.auto_allow_agents,
            cx,
        ))
        .children(trusted_card(cx))
        .children(repository_profiles_card(cx))
        .into_any_element()
}

/// The repositories "Always use this profile" was chosen for.
fn repository_profiles_card(cx: &App) -> Option<AnyElement> {
    let services = AppServices::global(cx);
    let rows: Vec<AnyElement> = services
        .state
        .repository_profiles
        .iter()
        .enumerate()
        .map(|(ix, (path, profile_id))| {
            let profile = services
                .profiles
                .find(profile_id)
                .map_or("a deleted profile".to_string(), |profile| {
                    profile.name.clone()
                });
            let name = std::path::Path::new(path)
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.clone());
            let key = path.clone();
            ui::setting_row(
                format!("{name} uses {profile}"),
                Some(path.clone().into()),
                Button::new(("settings-forget-repository-profile", ix))
                    .ghost()
                    .small()
                    .label("Forget")
                    .on_click(move |_, _, cx| {
                        let key = key.clone();
                        AppServices::update_state(cx, |state| {
                            state.repository_profiles.remove(&key);
                        })
                    }),
                cx,
            )
            .into_any_element()
        })
        .collect();
    if rows.is_empty() {
        return None;
    }
    Some(
        section(
            "settings-repository-profiles",
            "Profiles chosen for repositories",
            rows,
            cx,
        )
        .into_any_element(),
    )
}

fn command_card(
    state: Option<&cli_install::CliState>,
    checking: bool,
    ask_terminal: bool,
    cx: &App,
) -> AnyElement {
    use cli_install::CliState;
    let (description, button): (String, Option<&'static str>) = match state {
        None => ("Checking…".into(), None),
        Some(CliState::Installed(path)) => (
            format!(
                "Installed at {}. Try ryft status in a repository.",
                path.display()
            ),
            None,
        ),
        Some(CliState::NotOnPath(path)) => (
            format!(
                "Installed at {}, but new terminals don't find it yet.",
                path.display()
            ),
            Some("Add to PATH"),
        ),
        Some(CliState::Shadowed(path)) => (
            format!(
                "Another ryft at {} comes first on PATH and doesn't run this Ryft.",
                path.display()
            ),
            Some("Repair"),
        ),
        Some(CliState::Missing) => (
            if cfg!(windows) {
                "Not installed.".to_string()
            } else {
                "Not installed. Ryft links it into ~/.local/bin and adds that folder to PATH."
                    .to_string()
            },
            Some("Install"),
        ),
        Some(CliState::Unavailable(reason)) => (reason.clone(), None),
    };
    let action = match button {
        Some(label) => Button::new("settings-install-cli")
            .primary()
            .small()
            .label(label)
            .disabled(checking)
            .on_click(|_, window, cx| {
                run_setup(window, cx, |path| {
                    cli_install::install(path.as_ref(), &home_directory())
                })
            })
            .into_any_element(),
        None if checking => Spinner::new().small().into_any_element(),
        None => Button::new("settings-check-cli")
            .ghost()
            .small()
            .label("Check Again")
            .on_click(|_, _, cx| refresh_command_line(cx))
            .into_any_element(),
    };
    section(
        "settings-command-line",
        "Command line",
        vec![
            ui::setting_row("ryft command", Some(description.into()), action, cx),
            ui::setting_row(
                "Ask before terminal commands",
                Some(
                    "Show the approval dialog for commits and pushes you type in a terminal too, not only for coding agents."
                        .into(),
                ),
                Switch::new("settings-ask-terminal")
                    .checked(ask_terminal)
                    .on_change(|checked: &bool, _, cx| {
                        let checked = *checked;
                        AppServices::update_settings(cx, |settings| {
                            settings.ask_terminal_commands = checked
                        })
                    }),
                cx,
            ),
        ],
        cx,
    )
    .into_any_element()
}

fn agents_card(
    state: Option<&cli_install::CliState>,
    allow_agents: bool,
    auto_allow_agents: bool,
    cx: &App,
) -> AnyElement {
    use cli_install::SkillState;
    let home = home_directory();
    let mut rows = agent_permission_rows(allow_agents, auto_allow_agents, cx);
    let Some(state) = state else {
        return section("settings-agents", "Coding agents", rows, cx).into_any_element();
    };
    let command = cli_install::command_for_skill(state);
    let (found, missing): (Vec<_>, Vec<_>) = cli_install::AGENTS
        .iter()
        .partition(|agent| agent.is_installed(&home));
    let show_all = cx
        .try_global::<CommandLineSetup>()
        .is_some_and(|setup| setup.show_all_agents);
    let to_set_up: Vec<PathBuf> = found
        .iter()
        .map(|agent| agent.skill_path(&home))
        .filter(|path| {
            matches!(
                cli_install::skill_state(path, &command),
                SkillState::Missing | SkillState::Outdated
            )
        })
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    rows.extend(
        found
            .iter()
            .map(|agent| agent_row(agent, true, &home, &command, cx)),
    );
    if !missing.is_empty() {
        rows.push(ui::setting_row(
            if show_all {
                format!("{} agents not found", missing.len())
            } else {
                format!("{} more agents", missing.len())
            },
            Some(if show_all {
                "Ryft found none of their folders; a skill set up now is ready when you install one."
                    .into()
            } else {
                missing
                    .iter()
                    .map(|agent| agent.name)
                    .collect::<Vec<_>>()
                    .join(", ")
                    .into()
            }),
            Button::new("settings-agents-show-all")
                .ghost()
                .small()
                .icon(if show_all {
                    IconName::ChevronUp
                } else {
                    IconName::ChevronDown
                })
                .label(if show_all { "Show Less" } else { "Show All" })
                .on_click(|_, _, cx| {
                    let setup = cx.default_global::<CommandLineSetup>();
                    setup.show_all_agents = !setup.show_all_agents;
                    cx.refresh_windows();
                }),
            cx,
        ));
    }
    if show_all {
        rows.extend(
            missing
                .iter()
                .map(|agent| agent_row(agent, false, &home, &command, cx)),
        );
    }
    if to_set_up.len() > 1 {
        let command = command.clone();
        rows.push(ui::setting_row(
            "All agents",
            Some(
                format!(
                    "Set up the {} skill files these agents read.",
                    to_set_up.len()
                )
                .into(),
            ),
            Button::new("settings-agents-set-up-all")
                .primary()
                .small()
                .label("Set Up All")
                .on_click(move |_, window, cx| {
                    let (command, paths) = (command.clone(), to_set_up.clone());
                    run_setup(window, cx, move |_| {
                        for path in &paths {
                            cli_install::write_skill(path, &command)?;
                        }
                        Ok("Every coding agent found now commits through Ryft.".into())
                    })
                }),
            cx,
        ));
    }
    let text = cli_install::skill_text(&command);
    rows.push(ui::setting_row(
        if found.is_empty() {
            "No coding agents found"
        } else {
            "Other agents"
        },
        Some("Copy the instructions into an agent's AGENTS.md or rules.".into()),
        Button::new("settings-copy-agent-instructions")
            .ghost()
            .small()
            .label("Copy Instructions")
            .on_click(move |_, window, cx| {
                cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(text.clone()));
                window.push_notification(Notification::success("Copied the instructions"), cx);
            }),
        cx,
    ));
    section("settings-agents", "Coding agents", rows, cx).into_any_element()
}

/// The switches that let agents use Ryft, and use it without asking.
fn agent_permission_rows(allow_agents: bool, auto_allow_agents: bool, cx: &App) -> Vec<AnyElement> {
    vec![
        ui::setting_row(
            "Allow coding agents",
            Some(
                "Agents can commit and push with the ryft command, with your profile and signing. You approve each request in Ryft unless you allow them without asking."
                    .into(),
            ),
            Switch::new("settings-allow-agents")
                .checked(allow_agents)
                .on_change(|checked: &bool, _, cx| {
                    let checked = *checked;
                    if !checked {
                        crate::cli_requests::forget_trusted(cx);
                    }
                    AppServices::update_settings(cx, |settings| {
                        settings.allow_agents = checked;
                        // Allowing agents always starts with asking.
                        settings.auto_allow_agents = false;
                    })
                }),
            cx,
        ),
        ui::setting_row(
            "Allow without asking",
            Some(
                "Any agent can commit and push in every repository without your approval. Ryft still asks before a force push, and when it isn't sure which profile the repository belongs to."
                    .into(),
            ),
            Switch::new("settings-auto-allow-agents")
                .checked(allow_agents && auto_allow_agents)
                .disabled(!allow_agents)
                .on_change(|checked: &bool, _, cx| {
                    let checked = *checked;
                    AppServices::update_settings(cx, |settings| {
                        settings.auto_allow_agents = checked
                    })
                }),
            cx,
        ),
    ]
}

/// An agent's row in Coding agents: whether it has the skill, and the button
/// that sets it up, updates it or removes it.
fn agent_row(
    agent: &'static cli_install::Agent,
    installed: bool,
    home: &std::path::Path,
    command: &str,
    cx: &App,
) -> AnyElement {
    use cli_install::SkillState;
    let path = agent.skill_path(home);
    let shown = path
        .strip_prefix(home)
        .map(|relative| format!("~/{}", relative.display()))
        .unwrap_or_else(|_| path.display().to_string());
    let skill = cli_install::skill_state(&path, command);
    let description = match skill {
        SkillState::Current => format!("Knows to commit through Ryft ({shown})."),
        SkillState::Outdated => format!("The Ryft skill at {shown} is out of date."),
        SkillState::Custom => {
            format!("A ryft skill you edited or wrote is at {shown}; Ryft leaves it alone.")
        }
        SkillState::Missing if installed => {
            "Not set up: it still commits with git directly.".into()
        }
        SkillState::Missing => format!("Not found on this computer. Set Up writes {shown}."),
    };
    let (command, path) = (command.to_string(), path.clone());
    let button = match skill {
        SkillState::Missing | SkillState::Outdated => Some(
            Button::new(keyed_id("settings-agent-skill", agent.id))
                .outline()
                .small()
                .label(if skill == SkillState::Missing {
                    "Set Up"
                } else {
                    "Update"
                })
                .on_click(move |_, window, cx| {
                    let (command, path) = (command.clone(), path.clone());
                    run_setup(window, cx, move |_| {
                        cli_install::write_skill(&path, &command)
                            .map(|()| format!("Installed the Ryft skill at {}.", path.display()))
                    })
                }),
        ),
        SkillState::Current => Some(
            Button::new(keyed_id("settings-agent-skill", agent.id))
                .ghost()
                .small()
                .label("Remove")
                .on_click(move |_, window, cx| {
                    let path = path.clone();
                    run_setup(window, cx, move |_| {
                        cli_install::remove_skill(&path)
                            .map(|()| format!("Removed the Ryft skill from {}.", path.display()))
                    })
                }),
        ),
        SkillState::Custom => None,
    };
    ui::setting_row(
        agent.name,
        Some(description.into()),
        match button {
            Some(button) => button.into_any_element(),
            None => div().into_any_element(),
        },
        cx,
    )
}

fn trusted_card(cx: &App) -> Option<AnyElement> {
    let trusted = crate::cli_requests::trusted(cx);
    if trusted.is_empty() {
        return None;
    }
    let rows = trusted
        .into_iter()
        .enumerate()
        .map(|(ix, trust)| {
            let repository = trust
                .workdir
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| trust.workdir.display().to_string());
            let action = match trust.action {
                crate::cli_requests::Action::Commit => "commit to",
                crate::cli_requests::Action::Push => "push",
            };
            ui::setting_row(
                format!(
                    "{} may {action} {repository}",
                    crate::cli::agent_display_name(&trust.agent)
                ),
                Some(trust.workdir.display().to_string().into()),
                Button::new(("settings-revoke-trust", ix))
                    .ghost()
                    .small()
                    .label("Revoke")
                    .on_click(move |_, window, cx| {
                        crate::cli_requests::revoke(&trust, cx);
                        window.refresh();
                    }),
                cx,
            )
        })
        .collect();
    Some(
        section(
            "settings-trusted-agents",
            "Allowed without asking until Ryft quits",
            rows,
            cx,
        )
        .into_any_element(),
    )
}

fn privacy_section(telemetry: bool, cx: &App) -> AnyElement {
    let blocked = crate::telemetry::blocker(cx).is_some();
    section(
        "settings-privacy",
        "Privacy",
        vec![
            ui::setting_row(
                "Share anonymous usage data",
                Some(crate::telemetry::switch_description(cx).into()),
                Switch::new("settings-telemetry")
                    .checked(telemetry && !blocked)
                    .disabled(blocked)
                    .on_change(|checked: &bool, _, cx| {
                        let checked = *checked;
                        AppServices::update_settings(cx, |settings| settings.telemetry = checked)
                    }),
                cx,
            ),
            ui::setting_row(
                "Sent data",
                Some("Everything Ryft sent in the last 7 days.".into()),
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("settings-telemetry-info")
                            .ghost()
                            .small()
                            .label("What Ryft collects")
                            .on_click(|_, _, cx| cx.open_url(ryft_telemetry::INFO_URL)),
                    )
                    .child(
                        Button::new("settings-telemetry-show-sent")
                            .outline()
                            .small()
                            .label("Show Sent Data")
                            // Opening the folder would recreate what turning
                            // telemetry off wiped.
                            .disabled(!telemetry || blocked)
                            .on_click(|_, _, cx| crate::telemetry::show_sent_data(cx)),
                    ),
                cx,
            ),
        ],
        cx,
    )
    .into_any_element()
}

impl Render for SettingsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let page = self.page;
        let content = match page {
            SettingsPage::General => self.render_general(cx),
            SettingsPage::Appearance => self.render_appearance(cx),
            SettingsPage::Git => self.render_git(cx),
            SettingsPage::Profiles => self.profiles.clone().into_any_element(),
            SettingsPage::CommandLine => command_line_page(cx),
            SettingsPage::Shortcuts => self.render_shortcuts(window, cx),
        };
        v_flex()
            .id("settings")
            .track_focus(&self.focus)
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(
                TitleBar::new().child(
                    h_flex()
                        .w_full()
                        .justify_center()
                        .text_sm()
                        .font_semibold()
                        .child("Ryft Settings"),
                ),
            )
            .child(self.render_nav(cx))
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .child(
                        div()
                            .id("settings-content")
                            .size_full()
                            .overflow_y_scroll()
                            .track_scroll(&self.content_scroll)
                            .px_8()
                            .py_6()
                            .child(
                                v_flex()
                                    .w_full()
                                    .max_w(rems(60.))
                                    .mx_auto()
                                    .gap_4()
                                    .child(
                                        v_flex()
                                            .gap_1()
                                            .child(
                                                div()
                                                    .text_2xl()
                                                    .font_semibold()
                                                    .child(page.title()),
                                            )
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .text_color(cx.theme().muted_foreground)
                                                    .child(page.description()),
                                            ),
                                    )
                                    .child(content),
                            )
                            .test_support(),
                    )
                    .child(Scrollbar::vertical(&self.content_scroll)),
            )
            .child(Self::render_footer(cx))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProfileField {
    Name,
    AuthorName,
    AuthorEmail,
}

struct ProfileForm {
    profile_id: String,
    name: Entity<InputState>,
    author_name: Entity<InputState>,
    author_email: Entity<InputState>,
    /// The author email the form last showed, to tell edits made elsewhere
    /// (such as the signing setup's "Use …") from typing.
    loaded_email: String,
    email_error: Option<SharedString>,
    signing: Entity<SigningSetup>,
    _subscriptions: Vec<Subscription>,
}

pub struct ProfilesEditor {
    form: Option<ProfileForm>,
    token_states: HashMap<(String, String), bool>,
    loaded_accounts: Vec<HttpsAccount>,
    token_task: Task<()>,
    loaded_github: Option<String>,
    detected_keys: Vec<PathBuf>,
    _subscriptions: Vec<Subscription>,
}

fn secret_key(profile_id: &str, account: &HttpsAccount) -> SecretKey {
    SecretKey {
        profile_id: profile_id.to_string(),
        host: account.host.clone(),
        username: account.username.clone(),
    }
}

impl ProfilesEditor {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut editor = Self {
            form: None,
            token_states: HashMap::new(),
            loaded_accounts: Vec::new(),
            token_task: Task::ready(()),
            loaded_github: None,
            detected_keys: profile::detect_home_ssh_keys(),
            _subscriptions: vec![
                cx.observe_global::<AppServices>(|this, cx| {
                    let accounts = this
                        .selected_profile(cx)
                        .map(|profile| profile.https_accounts)
                        .unwrap_or_default();
                    if accounts != this.loaded_accounts {
                        this.load_token_states(cx);
                    }
                    cx.notify();
                }),
                // Signing in can fill in the author fields, so reload the form.
                cx.observe_global_in::<AppServices>(window, |this, window, cx| {
                    let Some(profile) = this.selected_profile(cx) else {
                        return;
                    };
                    let login = profile.github.as_ref().map(|account| account.login.clone());
                    if login != this.loaded_github {
                        this.select(profile.id, window, cx);
                    } else if let Some(form) = &mut this.form
                        && profile.author_email != form.loaded_email
                    {
                        form.loaded_email = profile.author_email.clone();
                        form.author_email.update(cx, |input, cx| {
                            input.set_value(profile.author_email, window, cx)
                        });
                    }
                }),
            ],
        };
        let active = AppServices::global(cx).active_profile().id.clone();
        editor.select(active, window, cx);
        editor
    }

    fn selected_profile(&self, cx: &App) -> Option<Profile> {
        find_profile(&self.form.as_ref()?.profile_id, cx)
    }

    fn select(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(profile) = find_profile(&id, cx) else {
            return;
        };
        let mut input = |value: &str, placeholder: &'static str| {
            let value = value.to_string();
            cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(placeholder)
                    .default_value(value)
            })
        };
        let name = input(&profile.name, "Profile name");
        let author_name = input(&profile.author_name, "Full name");
        let author_email = input(&profile.author_email, "name@example.com");
        let mut subscriptions = Vec::new();
        for (input, field) in [
            (&name, ProfileField::Name),
            (&author_name, ProfileField::AuthorName),
            (&author_email, ProfileField::AuthorEmail),
        ] {
            subscriptions.push(cx.subscribe_in(
                input,
                window,
                move |this, input, event: &InputEvent, _, cx| {
                    if matches!(event, InputEvent::Blur | InputEvent::PressEnter { .. }) {
                        let value = input.read(cx).value().to_string();
                        this.commit_field(field, value, cx);
                    }
                },
            ));
        }
        crate::telemetry::view_opened(View::SigningSetup, cx);
        let signing = cx.new(|cx| SigningSetup::new(id.clone(), window, cx));
        self.form = Some(ProfileForm {
            profile_id: id,
            name,
            author_name,
            author_email,
            loaded_email: profile.author_email.clone(),
            email_error: None,
            signing,
            _subscriptions: subscriptions,
        });
        self.loaded_github = profile.github.as_ref().map(|account| account.login.clone());
        self.load_token_states(cx);
        cx.notify();
    }

    fn commit_field(&mut self, field: ProfileField, value: String, cx: &mut Context<Self>) {
        let Some(form) = &mut self.form else {
            return;
        };
        let id = form.profile_id.clone();
        let value = value.trim().to_string();
        match field {
            ProfileField::Name => {
                if !value.is_empty() {
                    update_profile(&id, cx, |profile| profile.name = value);
                }
            }
            ProfileField::AuthorName => {
                update_profile(&id, cx, |profile| profile.author_name = value);
            }
            ProfileField::AuthorEmail => {
                if !value.contains('@') {
                    form.email_error = Some("Enter an email address containing “@”.".into());
                    cx.notify();
                    return;
                }
                form.email_error = None;
                update_profile(&id, cx, |profile| profile.author_email = value);
            }
        }
        cx.notify();
    }

    /// Reads which accounts have a stored token; the keychain may block.
    fn load_token_states(&mut self, cx: &mut Context<Self>) {
        let Some(profile) = self.selected_profile(cx) else {
            return;
        };
        self.loaded_accounts = profile.https_accounts.clone();
        let secrets = AppServices::global(cx).secrets.clone();
        let task = cx.background_spawn(async move {
            profile
                .https_accounts
                .iter()
                .map(|account| {
                    let saved = secrets
                        .get(&secret_key(&profile.id, account))
                        .log_err()
                        .flatten()
                        .is_some();
                    ((account.host.clone(), account.username.clone()), saved)
                })
                .collect::<HashMap<_, _>>()
        });
        self.token_task = cx.spawn(async move |this, cx| {
            let states = task.await;
            this.update(cx, |this, cx| {
                this.token_states = states;
                cx.notify();
            })
            .log_err();
        });
    }

    fn new_profile(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let profiles = &AppServices::global(cx).profiles.profiles;
        let color = (0..LANE_COLORS.len() as u8)
            .find(|color| !profiles.iter().any(|profile| profile.color == *color))
            .unwrap_or(0);
        let profile = Profile {
            name: "New Profile".to_string(),
            color,
            ..Profile::default()
        };
        let id = profile.id.clone();
        AppServices::update_profiles(cx, |profiles, _| profiles.profiles.push(profile));
        self.select(id, window, cx);
    }

    fn choose_path(&mut self, directories: bool, cx: &mut Context<Self>) {
        let Some(form) = &self.form else {
            return;
        };
        let id = form.profile_id.clone();
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: !directories,
            directories,
            multiple: false,
            prompt: Some("Choose".into()),
        });
        cx.spawn(async move |_, cx| {
            let Ok(Ok(Some(paths))) = paths.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            cx.update(|cx| {
                update_profile(&id, cx, |profile| {
                    if directories {
                        profile.clone_directory = Some(path);
                    } else {
                        profile.ssh_key_path = Some(path);
                    }
                })
            });
        })
        .detach();
    }

    fn delete_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(profile) = self.selected_profile(cx) else {
            return;
        };
        let editor = cx.entity().downgrade();
        dialogs::confirm(
            Confirmation::new(
                format!("Delete profile “{}”?", profile.name),
                "Delete Profile",
            )
            .danger()
            .description("Its saved credentials and recent repositories are removed as well."),
            move |window, cx| {
                delete_profile(&profile, window, cx);
                let active = AppServices::global(cx).active_profile().id.clone();
                editor
                    .update(cx, |editor, cx| editor.select(active, window, cx))
                    .log_err();
            },
            window,
            cx,
        );
    }

    fn render_profile_list(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let services = AppServices::global(cx);
        let active_id = services.active_profile().id.as_str();
        let selected = self.form.as_ref().map(|form| form.profile_id.as_str());
        let theme = cx.theme();
        h_flex()
            .flex_wrap()
            .gap_2()
            .py_2()
            .children(services.profiles.profiles.iter().map(|profile| {
                let id = profile.id.clone();
                let is_selected = selected == Some(id.as_str());
                let email: SharedString = if profile.author_email.is_empty() {
                    "No author email".into()
                } else {
                    profile.author_email.clone().into()
                };
                Button::new(keyed_id("profile-item", id.clone()))
                    .outline()
                    .selected(is_selected)
                    // The outline variant's selected fill is close to its
                    // hover tint; the primary edge keeps selection distinct.
                    .when(is_selected, |button| button.border_color(theme.primary))
                    .max_w_full()
                    .accessibility_label(profile.name.clone())
                    .tooltip(email)
                    .child(github::profile_avatar(profile, px(16.), cx))
                    .child(div().min_w_0().truncate().child(profile.name.clone()))
                    .when(id == active_id, |button| {
                        button.child(
                            div()
                                .flex_none()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child("Active"),
                        )
                    })
                    .on_click(
                        cx.listener(move |this, _, window, cx| this.select(id.clone(), window, cx)),
                    )
            }))
            .child(
                Button::new("profile-new")
                    .ghost()
                    .icon(IconName::Plus)
                    .label("New Profile")
                    .on_click(cx.listener(|this, _, window, cx| this.new_profile(window, cx))),
            )
    }

    fn render_form(
        &self,
        form: &ProfileForm,
        profile: &Profile,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let services = AppServices::global(cx);
        let is_active = services.active_profile().id == profile.id;
        let only_profile = services.profiles.profiles.len() <= 1;
        let id = profile.id.clone();
        let theme = cx.theme();
        let (danger, foreground, background, primary, border) = (
            theme.danger,
            theme.foreground,
            theme.background,
            theme.primary,
            theme.border,
        );
        let field_width = px(280.);
        let ssh_label: SharedString = profile.ssh_key_path.as_ref().map_or_else(
            || "Uses the SSH agent and ~/.ssh/config".into(),
            |path| workdir_label(path).into(),
        );
        let clone_label: SharedString = match &profile.clone_directory {
            Some(path) => workdir_label(path).into(),
            None => format!(
                "{} (default)",
                workdir_label(&dialogs::fallback_clone_parent())
            )
            .into(),
        };
        let color_id = id.clone();
        let identity = section(
            "profile-identity",
            "Identity",
            vec![
                ui::setting_row(
                    "Profile name",
                    None,
                    div()
                        .w(field_width)
                        .child(Input::new(&form.name).id("profile-name").small()),
                    cx,
                ),
                ui::setting_row(
                    "Color",
                    None,
                    h_flex()
                        .gap_1p5()
                        .children((0..LANE_COLORS.len() as u8).map(|color| {
                            let id = color_id.clone();
                            div()
                                .id(keyed_id("profile-color", color.to_string()))
                                .size(px(20.))
                                .rounded_full()
                                .cursor_pointer()
                                .bg(lane_color(color))
                                .border_2()
                                .border_color(if profile.color == color {
                                    foreground
                                } else {
                                    background
                                })
                                .on_click(move |_, _, cx| {
                                    update_profile(&id, cx, |profile| profile.color = color)
                                })
                                .test_support()
                        })),
                    cx,
                ),
                ui::setting_row(
                    "Author name",
                    None,
                    div().w(field_width).child(
                        Input::new(&form.author_name)
                            .id("profile-author-name")
                            .small(),
                    ),
                    cx,
                ),
                ui::setting_row(
                    "Author email",
                    None,
                    v_flex()
                        .w(field_width)
                        .gap_1()
                        .child(
                            Input::new(&form.author_email)
                                .id("profile-author-email")
                                .small(),
                        )
                        .when_some(form.email_error.clone(), |this, error| {
                            this.child(div().text_xs().text_color(danger).child(error))
                        }),
                    cx,
                ),
            ],
            cx,
        );
        let ssh_row = v_flex()
            .child(ui::setting_row(
                "SSH key",
                Some(ssh_label),
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("profile-ssh-choose")
                            .outline()
                            .small()
                            .label("Choose…")
                            .on_click(cx.listener(|this, _, _, cx| this.choose_path(false, cx))),
                    )
                    .child({
                        let id = id.clone();
                        Button::new("profile-ssh-clear")
                            .ghost()
                            .small()
                            .label("Use SSH agent / config")
                            .disabled(profile.ssh_key_path.is_none())
                            .on_click(move |_, _, cx| {
                                update_profile(&id, cx, |profile| profile.ssh_key_path = None)
                            })
                    }),
                cx,
            ))
            .when(!self.detected_keys.is_empty(), |this| {
                this.child(h_flex().flex_wrap().gap_1p5().pb_2().children(
                    self.detected_keys.iter().map(|path| {
                        let is_selected = profile.ssh_key_path.as_deref() == Some(path.as_path());
                        let id = id.clone();
                        let key_path = path.clone();
                        let name = path
                            .file_name()
                            .map(|name| name.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        h_flex()
                            .id(keyed_id("profile-ssh-key", path.display().to_string()))
                            .gap_1()
                            .px_2()
                            .py_0p5()
                            .rounded_full()
                            .border_1()
                            .text_xs()
                            .cursor_pointer()
                            .border_color(if is_selected { primary } else { border })
                            .when(is_selected, |this| this.text_color(primary))
                            .child(Icon::new(IconName::KeyRound).xsmall())
                            .child(name)
                            .on_click(move |_, _, cx| {
                                let key_path = key_path.clone();
                                update_profile(&id, cx, |profile| {
                                    profile.ssh_key_path = Some(key_path)
                                })
                            })
                            .test_support()
                    }),
                ))
            })
            .into_any_element();
        let keys = section("profile-keys", "SSH", vec![ssh_row], cx);
        let signing = section(
            "profile-signing",
            "Commit signing",
            vec![div().py_2().child(form.signing.clone()).into_any_element()],
            cx,
        );
        let cloning = section(
            "profile-cloning",
            "Cloning",
            vec![ui::setting_row(
                "Default clone folder",
                Some(clone_label),
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("profile-clone-choose")
                            .outline()
                            .small()
                            .label("Choose…")
                            .on_click(cx.listener(|this, _, _, cx| this.choose_path(true, cx))),
                    )
                    .child({
                        let id = id.clone();
                        Button::new("profile-clone-clear")
                            .ghost()
                            .small()
                            .label("Clear")
                            .disabled(profile.clone_directory.is_none())
                            .on_click(move |_, _, cx| {
                                update_profile(&id, cx, |profile| profile.clone_directory = None)
                            })
                    }),
                cx,
            )],
            cx,
        );
        let github = section(
            "profile-github",
            "GitHub",
            vec![
                div()
                    .py_2()
                    .child(self.render_github(profile, cx))
                    .into_any_element(),
            ],
            cx,
        );
        let accounts = section(
            "profile-accounts",
            "HTTPS accounts",
            vec![
                div()
                    .py_2()
                    .child(self.render_accounts(profile, cx))
                    .into_any_element(),
            ],
            cx,
        );
        v_flex()
            .id("profile-form")
            .w_full()
            .gap_2()
            .child(identity)
            .child(github)
            .children({
                #[cfg(feature = "chatgpt-plan-preview")]
                let card = Some(
                    section(
                        "profile-ai",
                        "AI",
                        vec![crate::chatgpt_settings::row(profile, cx).into_any_element()],
                        cx,
                    )
                    .into_any_element(),
                );
                #[cfg(not(feature = "chatgpt-plan-preview"))]
                let card = None::<gpui_kit::AnyElement>;
                card
            })
            .child(keys)
            .child(signing)
            .child(accounts)
            .child(cloning)
            .child(
                h_flex()
                    .gap_2()
                    .child({
                        let id = id.clone();
                        Button::new("profile-make-active")
                            .primary()
                            .small()
                            .label(if is_active {
                                "Active Profile"
                            } else {
                                "Make Active"
                            })
                            .disabled(is_active)
                            .on_click(move |_, _, cx| switch_profile(&id, cx))
                    })
                    .child(div().flex_1())
                    .child(
                        Button::new("profile-delete")
                            .danger()
                            .small()
                            .label("Delete Profile…")
                            .disabled(only_profile)
                            .on_click(
                                cx.listener(|this, _, window, cx| this.delete_selected(window, cx)),
                            ),
                    ),
            )
    }

    fn render_github(&self, profile: &Profile, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(account) = profile.github.clone() else {
            let device_id = profile.id.clone();
            let cli_id = profile.id.clone();
            let token_id = profile.id.clone();
            return v_flex()
                .gap_2()
                .child(
                    div()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child("Sign in to see pull requests, Actions runs and CI status, and to clone your repositories."),
                )
                .child(
                    h_flex()
                        .gap_2()
                        .child(
                            Button::new("profile-github-sign-in")
                                .primary()
                                .small()
                                .icon(gpui_kit::assets::IconName::Github)
                                .label("Sign In with GitHub…")
                                .on_click(move |_, window, cx| {
                                    github::open_device_sign_in(device_id.clone(), window, cx)
                                }),
                        )
                        .child(
                            Button::new("profile-github-cli")
                                .outline()
                                .small()
                                .label("Use GitHub CLI Login")
                                .on_click(move |_, window, cx| {
                                    github::sign_in_with_github_cli(cli_id.clone(), window, cx)
                                }),
                        )
                        .child(
                            Button::new("profile-github-token")
                                .ghost()
                                .small()
                                .label("Use a Token…")
                                .on_click(move |_, window, cx| {
                                    github::open_token_sign_in(token_id.clone(), window, cx)
                                }),
                        ),
                )
                .into_any_element();
        };
        let sign_out_id = profile.id.clone();
        v_flex()
            .gap_2()
            .child(
                h_flex()
                    .gap_3()
                    .child(github::profile_avatar(profile, px(32.), cx))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div().text_sm().font_semibold().child(
                                    account
                                        .name
                                        .clone()
                                        .unwrap_or_else(|| account.login.clone()),
                                ),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(format!("@{}", account.login)),
                            ),
                    )
                    .child(
                        Button::new("profile-github-sign-out")
                            .ghost()
                            .small()
                            .label("Sign Out")
                            .on_click(move |_, _, cx| github::sign_out(&sign_out_id, cx)),
                    ),
            )
            .into_any_element()
    }

    fn render_accounts(&self, profile: &Profile, cx: &mut Context<Self>) -> impl IntoElement {
        let profile_id = profile.id.clone();
        let add_profile_id = profile.id.clone();
        let editor = cx.entity().downgrade();
        let add_editor = editor.clone();
        v_flex()
            .gap_1()
            .when(profile.https_accounts.is_empty(), |this| {
                this.child(
                    div()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child("No accounts. Git's credential helpers answer HTTPS sign-ins."),
                )
            })
            .children(profile.https_accounts.iter().map(|account| {
                let key = format!("{}/{}", account.host, account.username);
                let saved = self
                    .token_states
                    .get(&(account.host.clone(), account.username.clone()))
                    .copied();
                let from_github_cli = profile.github.as_ref().is_some_and(|github| {
                    github.token_source == ryft_config::TokenSource::GithubCli
                        && account.host == github::HOST
                        && account.username == github.login
                });
                let (state, color) = match saved {
                    _ if from_github_cli => ("From GitHub CLI", cx.theme().success),
                    Some(true) => ("Token saved", cx.theme().success),
                    Some(false) => ("No token", cx.theme().muted_foreground),
                    None => ("Checking…", cx.theme().muted_foreground),
                };
                let set_account = account.clone();
                let set_profile = profile_id.clone();
                let remove_account = account.clone();
                let remove_profile = profile_id.clone();
                let set_editor = editor.clone();
                h_flex()
                    .gap_2()
                    .py_1()
                    .text_sm()
                    .child(div().child(account.host.clone()))
                    .child(div().text_color(cx.theme().muted_foreground).child("·"))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(account.username.clone()),
                    )
                    .child(div().text_xs().text_color(color).child(state))
                    .child(
                        Button::new(keyed_id("account-set-token", key.clone()))
                            .outline()
                            .xsmall()
                            .label("Set Token…")
                            .on_click(move |_, window, cx| {
                                open_set_token(
                                    set_editor.clone(),
                                    set_profile.clone(),
                                    set_account.clone(),
                                    window,
                                    cx,
                                )
                            }),
                    )
                    .child(
                        Button::new(keyed_id("account-remove", key))
                            .ghost()
                            .xsmall()
                            .label("Remove")
                            .on_click(move |_, window, cx| {
                                confirm_remove_account(
                                    remove_profile.clone(),
                                    remove_account.clone(),
                                    window,
                                    cx,
                                )
                            }),
                    )
            }))
            .child(
                h_flex().child(
                    Button::new("profile-add-account")
                        .outline()
                        .small()
                        .icon(gpui_kit::assets::IconName::Plus)
                        .label("Add Account…")
                        .on_click(move |_, window, cx| {
                            open_add_account(add_editor.clone(), add_profile_id.clone(), window, cx)
                        }),
                ),
            )
    }
}

impl Render for ProfilesEditor {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let profile = self.selected_profile(cx);
        let form = match (&self.form, profile) {
            (Some(form), Some(profile)) => self.render_form(form, &profile, cx).into_any_element(),
            _ => div()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child("Select a profile")
                .into_any_element(),
        };
        v_flex()
            .w_full()
            .gap_2()
            .child(section(
                "profile-picker",
                "All profiles",
                vec![self.render_profile_list(cx).into_any_element()],
                cx,
            ))
            .child(form)
    }
}

pub fn switch_profile(id: &str, cx: &mut App) {
    let services = AppServices::global(cx);
    if services.profiles.find(id).is_none() || services.active_profile().id == id {
        return;
    }
    if profile_switch_blocked(cx) {
        return;
    }
    #[cfg(feature = "chatgpt-plan-preview")]
    let previous = AppServices::global(cx).active_profile().id.clone();
    #[cfg(feature = "chatgpt-plan-preview")]
    crate::ai_requests::invalidate(&previous, cx);
    let id = id.to_string();
    AppServices::update_profiles(cx, |_, state| state.active_profile_id = Some(id));
}

/// Switching profiles replaces the open tabs, which would drop an operation
/// running in one of them; says so instead.
fn profile_switch_blocked(cx: &mut App) -> bool {
    let services = AppServices::global(cx);
    let Some(blocker) = services
        .workspace
        .as_ref()
        .and_then(WeakEntity::upgrade)
        .and_then(|workspace| workspace.read(cx).switch_blocker(cx))
    else {
        return false;
    };
    if let Some(window) = cx.active_window().or(services.main_window) {
        window
            .update(cx, |_, window, cx| {
                window.push_notification(Notification::warning(blocker), cx)
            })
            .log_err();
    }
    true
}

fn delete_profile(profile: &Profile, _window: &mut Window, cx: &mut App) {
    let id = profile.id.clone();
    if AppServices::global(cx).active_profile().id == id && profile_switch_blocked(cx) {
        return;
    }
    AppServices::update_profiles(cx, |profiles, state| {
        profiles.profiles.retain(|candidate| candidate.id != id);
        state.recent_repositories.remove(&id);
        state.open_tabs.remove(&id);
        if state.active_profile_id.as_deref() == Some(id.as_str()) {
            state.active_profile_id = profiles.profiles.first().map(|profile| profile.id.clone());
        }
    });
    #[cfg(feature = "chatgpt-plan-preview")]
    crate::chatgpt_settings::remove_profile(profile, _window, cx);
    let secrets = AppServices::global(cx).secrets.clone();
    let keys: Vec<SecretKey> = profile
        .https_accounts
        .iter()
        .map(|account| secret_key(&profile.id, account))
        .collect();
    cx.background_spawn(async move {
        for key in keys {
            github::delete_https_token(&*secrets, &key).log_err();
        }
    })
    .detach();
}

fn store_token(key: SecretKey, token: String, editor: WeakEntity<ProfilesEditor>, cx: &mut App) {
    let secrets = AppServices::global(cx).secrets.clone();
    let task =
        cx.background_spawn(async move { github::store_https_token(&*secrets, &key, &token) });
    cx.spawn(async move |cx| {
        task.await.log_err();
        editor
            .update(cx, |editor, cx| editor.load_token_states(cx))
            .log_err();
    })
    .detach();
}

fn open_set_token(
    editor: WeakEntity<ProfilesEditor>,
    profile_id: String,
    account: HttpsAccount,
    window: &mut Window,
    cx: &mut App,
) {
    let token = cx.new(|cx| {
        InputState::new(window, cx)
            .masked(true)
            .placeholder("Personal access token")
    });
    let focused = Rc::new(Cell::new(false));
    window.open_dialog(cx, move |dialog, window, cx| {
        focus_once(&focused, &token, window, cx);
        let ok_token = token.clone();
        let key = secret_key(&profile_id, &account);
        let editor = editor.clone();
        dialog
            .title(format!("Token for {}@{}", account.username, account.host))
            .w(px(440.))
            .child(
                v_flex()
                    .gap_2()
                    .child(
                        div()
                            .text_sm()
                            .text_color(cx.theme().muted_foreground)
                            .child("Stored in the system keychain and used only for this profile."),
                    )
                    .child(Input::new(&token).id("token-input")),
            )
            .footer(dialog_buttons("Save Token"))
            .on_ok(move |_, _, cx| {
                let value = ok_token.read(cx).value().trim().to_string();
                if value.is_empty() {
                    return false;
                }
                store_token(key.clone(), value, editor.clone(), cx);
                true
            })
    });
}

fn confirm_remove_account(
    profile_id: String,
    account: HttpsAccount,
    window: &mut Window,
    cx: &mut App,
) {
    dialogs::confirm(
        Confirmation::new(
            format!("Remove {}@{}?", account.username, account.host),
            "Remove",
        )
        .danger()
        .description("The account and its saved token are removed from this profile."),
        move |_, cx| {
            let key = secret_key(&profile_id, &account);
            update_profile(&profile_id, cx, |profile| {
                profile
                    .https_accounts
                    .retain(|candidate| *candidate != account)
            });
            let secrets = AppServices::global(cx).secrets.clone();
            cx.background_spawn(async move {
                github::delete_https_token(&*secrets, &key).log_err();
            })
            .detach();
        },
        window,
        cx,
    );
}

fn host_error(host: &str) -> Option<&'static str> {
    if host.is_empty() {
        Some("Enter a host such as github.com")
    } else if host.contains("://") || host.contains('/') || host.contains(char::is_whitespace) {
        Some("Enter only the host name, without https:// or a path")
    } else {
        None
    }
}

fn open_add_account(
    editor: WeakEntity<ProfilesEditor>,
    profile_id: String,
    window: &mut Window,
    cx: &mut App,
) {
    let host = cx.new(|cx| InputState::new(window, cx).placeholder("github.com"));
    let username = cx.new(|cx| InputState::new(window, cx).placeholder("Username"));
    let token = cx.new(|cx| {
        InputState::new(window, cx)
            .masked(true)
            .placeholder("Optional personal access token")
    });
    let focused = Rc::new(Cell::new(false));
    window.open_dialog(cx, move |dialog, window, cx| {
        focus_once(&focused, &host, window, cx);
        let host_value = host.read(cx).value().trim().to_string();
        let error = (!host_value.is_empty())
            .then(|| host_error(&host_value))
            .flatten();
        let (ok_host, ok_username, ok_token) = (host.clone(), username.clone(), token.clone());
        let profile_id = profile_id.clone();
        let editor = editor.clone();
        let label = |text: &'static str| div().text_xs().child(text);
        dialog
            .title("Add HTTPS Account")
            .w(px(440.))
            .child(
                v_flex()
                    .gap_3()
                    .child(
                        v_flex()
                            .gap_1()
                            .child(label("Host"))
                            .child(Input::new(&host).id("account-host")),
                    )
                    .when_some(error, |this, error| {
                        this.child(div().text_xs().text_color(cx.theme().danger).child(error))
                    })
                    .child(
                        v_flex()
                            .gap_1()
                            .child(label("Username"))
                            .child(Input::new(&username).id("account-username")),
                    )
                    .child(
                        v_flex()
                            .gap_1()
                            .child(label("Token"))
                            .child(Input::new(&token).id("account-token")),
                    ),
            )
            .footer(dialog_buttons("Add Account"))
            .on_ok(move |_, _, cx| {
                let host = ok_host.read(cx).value().trim().to_string();
                let username = ok_username.read(cx).value().trim().to_string();
                let token = ok_token.read(cx).value().trim().to_string();
                if host_error(&host).is_some() || username.is_empty() {
                    return false;
                }
                let account = HttpsAccount { host, username };
                let key = secret_key(&profile_id, &account);
                update_profile(&profile_id, cx, |profile| {
                    if !profile.https_accounts.contains(&account) {
                        profile.https_accounts.push(account);
                    }
                });
                if !token.is_empty() {
                    store_token(key, token, editor.clone(), cx);
                }
                true
            })
    });
}

#[cfg(test)]
mod tests {
    use super::host_error;

    #[test]
    fn account_hosts_are_bare_host_names() {
        assert_eq!(host_error("github.com"), None);
        assert_eq!(host_error("git.example.com:8443"), None);
        assert!(host_error("").is_some());
        assert!(host_error("https://github.com").is_some());
        assert!(host_error("github.com/acme").is_some());
    }
}

#[cfg(test)]
pub(crate) mod ui_tests {
    use std::time::Duration;

    use gpui_kit::{
        AnyWindowHandle, AppContext as _, Context, ElementId, IntoElement, ParentElement as _,
        Render, ScrollDelta, TestAppContext, Window, WindowOptions, div, point, px,
        test::{TestAppContextExt as _, TestWindowExt as _},
    };
    use ryft_config::{Appearance, PullMode, SigningFormat};
    use ryft_telemetry::Event;

    use super::{SettingsPage, SettingsView, SettingsWindow, open_settings};
    use crate::{
        keyed_id,
        telemetry::{self, test_support::start_with_mock_server},
        workspace::{AppServices, tests::init_test_app},
    };

    const TIMEOUT: Duration = Duration::from_secs(30);

    async fn click_when_shown(
        cx: &mut TestAppContext,
        handle: AnyWindowHandle,
        id: impl Into<ElementId>,
    ) {
        let id = id.into();
        let target = id.clone();
        cx.wait_for(handle, TIMEOUT, move |window, _| {
            window.try_find(target.clone()).is_some()
        })
        .await;
        cx.update_window(handle, |_, window, cx| window.click(id, cx))
            .unwrap();
        cx.run_until_parked();
    }

    /// Scrolls the settings page until `id` is on screen, then clicks it.
    pub(crate) async fn click_scrolled_into_view(
        cx: &mut TestAppContext,
        handle: AnyWindowHandle,
        id: impl Into<ElementId>,
    ) {
        let id = id.into();
        let target = id.clone();
        cx.wait_for(handle, TIMEOUT, move |window, _| {
            window.try_find(target.clone()).is_some()
        })
        .await;
        for _ in 0..50 {
            let visible = cx
                .update_window(handle, |_, window, _| window.find(id.clone()).visible())
                .unwrap();
            if visible {
                break;
            }
            cx.update_window(handle, |_, window, cx| {
                window.scroll(
                    "settings-content",
                    ScrollDelta::Pixels(point(px(0.), px(-120.))),
                    cx,
                )
            })
            .unwrap();
            cx.run_until_parked();
        }
        cx.update_window(handle, |_, window, cx| window.click(id, cx))
            .unwrap();
        cx.run_until_parked();
    }

    #[gpui_kit::test]
    async fn settings_pages_switch_and_apply(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let config_dir = tempfile::tempdir().unwrap();
        cx.update(|cx| init_test_app(config_dir.path(), cx));
        // Registered like `open_settings` does, so it finds this window.
        let (handle, view) = cx.update(|cx| {
            let (handle, view) =
                gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                    cx.new(|cx| SettingsView::new(SettingsPage::General, window, cx))
                })
                .unwrap();
            cx.set_global(SettingsWindow(Some((handle, view.downgrade()))));
            (handle, view)
        });

        cx.wait_for(handle, TIMEOUT, |window, _| {
            window
                .try_find(keyed_id("settings-nav", "appearance"))
                .is_some()
        })
        .await;
        // Both the page buttons and the theme tiles are reachable by keyboard.
        let tab_to_and_press =
            |id: ElementId, window: &mut gpui_kit::Window, cx: &mut gpui_kit::App| {
                // Window chrome may contribute tab stops before the target.
                for _ in 0..20 {
                    window.press("tab", cx);
                    if window.find(id.clone()).focused() == Some(true) {
                        break;
                    }
                }
                assert_eq!(window.find(id).focused(), Some(true));
                window.press("enter", cx);
            };
        cx.update_window(handle, |_, window, cx| {
            tab_to_and_press(keyed_id("settings-nav", "appearance"), window, cx)
        })
        .unwrap();
        assert_eq!(
            cx.update(|cx| view.read(cx).page()),
            SettingsPage::Appearance
        );
        cx.run_until_parked();
        cx.update_window(handle, |_, window, cx| {
            tab_to_and_press(keyed_id("theme-tile", "light"), window, cx)
        })
        .unwrap();
        assert_eq!(
            cx.update(|cx| AppServices::global(cx).settings.appearance),
            Appearance::Light
        );

        click_when_shown(cx, handle, keyed_id("settings-nav", "git")).await;
        click_when_shown(cx, handle, keyed_id("settings-pull-mode", "rebase")).await;
        assert_eq!(
            cx.update(|cx| AppServices::global(cx).settings.pull_mode),
            PullMode::Rebase
        );

        click_when_shown(cx, handle, keyed_id("settings-nav", "profiles")).await;
        cx.wait_for(handle, TIMEOUT, |window, _| {
            window.try_find("profile-name").is_some()
        })
        .await;
        let signing_format = |cx: &mut TestAppContext| {
            cx.update(|cx| {
                AppServices::global(cx)
                    .active_profile()
                    .signing
                    .as_ref()
                    .map(|signing| signing.format)
            })
        };
        click_scrolled_into_view(cx, handle, keyed_id("signing-format", "ssh")).await;
        assert_eq!(signing_format(cx), Some(SigningFormat::Ssh));
        click_scrolled_into_view(cx, handle, keyed_id("signing-format", "off")).await;
        assert_eq!(signing_format(cx), None);

        cx.update(|cx| open_settings(SettingsPage::Shortcuts, cx));
        assert_eq!(
            cx.update(|cx| view.read(cx).page()),
            SettingsPage::Shortcuts
        );
        // Switching pages starts at the top, not where Profiles was scrolled to.
        click_when_shown(cx, handle, keyed_id("settings-nav", "profiles")).await;
        cx.wait_for(handle, TIMEOUT, |window, _| {
            window.try_find("profile-name").is_some()
        })
        .await;
        cx.update_window(handle, |_, window, _| {
            assert!(window.find("profile-name").visible());
        })
        .unwrap();
    }

    /// Only the switches: the whole page looks up the real PATH and home.
    struct AgentSwitches;

    impl Render for AgentSwitches {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let settings = &AppServices::global(cx).settings;
            let (allow, auto_allow) = (settings.allow_agents, settings.auto_allow_agents);
            div().children(super::agent_permission_rows(allow, auto_allow, cx))
        }
    }

    #[gpui_kit::test]
    async fn turning_agents_off_also_ends_allowing_without_asking(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let config_dir = tempfile::tempdir().unwrap();
        cx.update(|cx| init_test_app(config_dir.path(), cx));
        let (handle, _view) = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |_, cx| {
                cx.new(|_| AgentSwitches)
            })
            .unwrap()
        });
        let allowed = |cx: &mut TestAppContext| {
            cx.update(|cx| {
                let settings = &AppServices::global(cx).settings;
                (settings.allow_agents, settings.auto_allow_agents)
            })
        };

        click_when_shown(cx, handle, "settings-auto-allow-agents").await;
        assert_eq!(allowed(cx), (false, false), "needs agents allowed first");
        click_when_shown(cx, handle, "settings-allow-agents").await;
        assert_eq!(allowed(cx), (true, false));
        click_when_shown(cx, handle, "settings-auto-allow-agents").await;
        assert_eq!(allowed(cx), (true, true));
        click_when_shown(cx, handle, "settings-allow-agents").await;
        assert_eq!(allowed(cx), (false, false));
        click_when_shown(cx, handle, "settings-allow-agents").await;
        assert_eq!(allowed(cx), (true, false));
    }

    #[gpui_kit::test]
    async fn turning_telemetry_off_wipes_it(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let config_dir = tempfile::tempdir().unwrap();
        let (server, directory) = cx.update(|cx| {
            init_test_app(config_dir.path(), cx);
            let server = start_with_mock_server(cx);
            telemetry::record(cx, Event::RepositoryInitialized {});
            // Saves the queue; nothing is sent before the notice.
            assert!(telemetry::tick(cx).is_none());
            (server, telemetry::directory(cx))
        });
        assert!(directory.join("queue.jsonl").exists());
        assert!(cx.update(|cx| AppServices::global(cx).state.telemetry_id.is_some()));

        let (handle, _) = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| SettingsView::new(SettingsPage::General, window, cx))
            })
            .unwrap()
        });
        click_scrolled_into_view(cx, handle, "settings-telemetry").await;
        cx.update(|cx| {
            let services = AppServices::global(cx);
            assert!(!services.settings.telemetry);
            assert_eq!(services.state.telemetry_id, None);
        });
        assert!(!directory.exists());

        cx.update(|cx| {
            telemetry::mark_notice_seen(cx);
            telemetry::record(cx, Event::RepositoryInitialized {});
            assert!(telemetry::tick(cx).is_none());
        });
        assert!(!directory.exists());
        assert!(server.requests().is_empty());
    }
}
