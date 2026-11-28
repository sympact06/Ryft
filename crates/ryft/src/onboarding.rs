//! The setup assistant: a card of eight steps in the main window, shown once
//! on first launch and again from "Set Up Ryft…".

use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

use gpui_kit::assets::IconName;
use gpui_kit::base::{Easing, Sequence, Transition, transition};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _, ThemeStyled as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Input, InputEvent, InputState},
    spinner::Spinner,
    switch::Switch,
    v_flex,
};
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Div, Entity, EventEmitter, FocusHandle, Focusable,
    Global, InteractiveElement as _, IntoElement, KeyBinding, ParentElement as _,
    PathPromptOptions, Render, SharedString, StatefulInteractiveElement as _, Styled as _,
    Subscription, Task, TestSupportExt as _, Window, div, prelude::FluentBuilder as _, px,
};
use ryft_config::{Appearance, Profile};
use ryft_telemetry::{
    Event,
    event::{OnboardingAction, OnboardingStep},
};

use crate::{
    ResultExt as _, brand, dialogs, github, graph_view, keyed_id, profile,
    signing_view::SigningSetup,
    telemetry,
    theme::{LANE_COLORS, lane_color},
    ui,
    workspace::{AppServices, choose_git_executable, workdir_label},
};

gpui_kit::actions!(ryft, [OnboardingContinue]);

pub fn init(cx: &mut App) {
    cx.bind_keys([KeyBinding::new(
        "enter",
        OnboardingContinue,
        Some("Onboarding"),
    )]);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Welcome,
    Git,
    Identity,
    GitHub,
    Keys,
    Appearance,
    Workflow,
    Start,
}

const STEPS: [Step; 8] = [
    Step::Welcome,
    Step::Git,
    Step::Identity,
    Step::GitHub,
    Step::Keys,
    Step::Appearance,
    Step::Workflow,
    Step::Start,
];

impl Step {
    /// Keys the step's page element, `onboarding-page:<key>`.
    fn key(self) -> &'static str {
        match self {
            Step::Welcome => "welcome",
            Step::Git => "git",
            Step::Identity => "identity",
            Step::GitHub => "github",
            Step::Keys => "keys",
            Step::Appearance => "appearance",
            Step::Workflow => "workflow",
            Step::Start => "start",
        }
    }

    /// The header tile: an icon and a lane color index.
    fn tile(self) -> (IconName, u8) {
        match self {
            Step::Welcome => (IconName::Sparkles, 0),
            Step::Git => (IconName::Terminal, 2),
            Step::Identity => (IconName::UserRound, 0),
            Step::GitHub => (IconName::Github, 4),
            Step::Keys => (IconName::KeyRound, 6),
            Step::Appearance => (IconName::Palette, 3),
            Step::Workflow => (IconName::Zap, 1),
            Step::Start => (IconName::Rocket, 5),
        }
    }

    fn title(self) -> &'static str {
        match self {
            Step::Welcome => "Welcome to Ryft",
            Step::Git => "Git",
            Step::Identity => "Who are you?",
            Step::GitHub => "Connect GitHub",
            Step::Keys => "Keys & signing",
            Step::Appearance => "Make it yours",
            Step::Workflow => "How you work",
            Step::Start => "You're all set",
        }
    }

    fn subtitle(self) -> &'static str {
        match self {
            Step::Welcome => {
                "A fast, native Git client. Setup takes about a minute, and you can change everything later in Settings."
            }
            Step::Git => {
                "Ryft runs your own git, so your SSH config, credential helpers and hooks just work."
            }
            Step::Identity => {
                "Commits made in Ryft use this name and email. Profiles let you keep work and personal identities apart."
            }
            Step::GitHub => {
                "See pull requests, Actions runs and issues, clone your repositories and push over HTTPS without passwords."
            }
            Step::Keys => {
                "Choose how Ryft authenticates over SSH and whether your commits are signed."
            }
            Step::Appearance => "Pick a theme and text size. Changes apply right away.",
            Step::Workflow => "Defaults for cloning, fetching and pulling.",
            Step::Start => "Open a repository to get started.",
        }
    }

    fn telemetry_step(self) -> OnboardingStep {
        match self {
            Step::Welcome => OnboardingStep::Welcome,
            Step::Git => OnboardingStep::Git,
            Step::Identity => OnboardingStep::Identity,
            Step::GitHub => OnboardingStep::Github,
            Step::Keys => OnboardingStep::Keys,
            Step::Appearance => OnboardingStep::Appearance,
            Step::Workflow => OnboardingStep::Workflow,
            Step::Start => OnboardingStep::Start,
        }
    }
}

/// When the assistant was first shown this run; `onboarding_finished`
/// measures from here, so running it again from Settings keeps counting.
struct FirstShown(Instant);

impl Global for FirstShown {}

/// What the workspace does once the assistant closes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FinishAction {
    None,
    Open,
    Clone,
    Init,
    OpenRecent(PathBuf),
}

pub enum OnboardingEvent {
    Finished(FinishAction),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum SshChoice {
    Agent,
    Key(PathBuf),
}

pub struct Onboarding {
    focus_handle: FocusHandle,
    step: usize,
    /// 1.0 when the last move went forward, -1.0 when it went back.
    direction: f32,
    /// Bumped on every step change; keys the entrance sequences so they replay.
    generation: usize,
    closing: bool,
    profile_id: String,
    profile_name: Entity<InputState>,
    author_name: Entity<InputState>,
    author_email: Entity<InputState>,
    color: u8,
    ssh_choice: SshChoice,
    detected_keys: Vec<PathBuf>,
    signing: Entity<SigningSetup>,
    default_branch: Entity<InputState>,
    branch_error: Option<SharedString>,
    finish_task: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<OnboardingEvent> for Onboarding {}

impl Focusable for Onboarding {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

fn ms(milliseconds: u64) -> Duration {
    Duration::from_millis(milliseconds)
}

fn trimmed(input: &Entity<InputState>, cx: &App) -> String {
    input.read(cx).value().trim().to_string()
}

impl Onboarding {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let services = AppServices::global(cx);
        let profile = services.active_profile().clone();
        let branch = services.settings.default_branch_name.clone();
        let mut input = |value: &str, placeholder: &'static str| {
            let value = value.to_string();
            cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(placeholder)
                    .default_value(value)
            })
        };
        let profile_name = input(&profile.name, "Personal");
        let author_name = input(&profile.author_name, "Ada Lovelace");
        let author_email = input(&profile.author_email, "ada@example.com");
        let default_branch = input(&branch, "main");
        let mut subscriptions = vec![cx.observe_global::<AppServices>(|_, cx| cx.notify())];
        for input in [&profile_name, &author_name, &author_email] {
            subscriptions.push(cx.subscribe_in(
                input,
                window,
                |this, _, event: &InputEvent, window, cx| match event {
                    InputEvent::Change => cx.notify(),
                    InputEvent::PressEnter { .. } => this.go(1, window, cx),
                    InputEvent::Focus | InputEvent::Blur => {}
                },
            ));
        }
        subscriptions.push(cx.subscribe_in(
            &default_branch,
            window,
            |this, input, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Blur | InputEvent::PressEnter { .. }) {
                    let name = input.read(cx).value().to_string();
                    this.branch_error = ui::apply_default_branch(&name, cx);
                    cx.notify();
                }
            },
        ));
        if !cx.has_global::<FirstShown>() {
            cx.set_global(FirstShown(Instant::now()));
        }
        record_step(STEPS[0], OnboardingAction::Shown, cx);
        Self {
            focus_handle: cx.focus_handle(),
            step: 0,
            direction: 1.0,
            generation: 0,
            closing: false,
            profile_id: profile.id.clone(),
            profile_name,
            author_name,
            author_email,
            color: profile.color,
            ssh_choice: profile
                .ssh_key_path
                .clone()
                .map_or(SshChoice::Agent, SshChoice::Key),
            detected_keys: profile::detect_home_ssh_keys(),
            signing: cx.new(|cx| SigningSetup::new(profile.id.clone(), window, cx)),
            default_branch,
            branch_error: None,
            finish_task: Task::ready(()),
            _subscriptions: subscriptions,
        }
    }

    fn current(&self) -> Step {
        STEPS[self.step]
    }

    fn profile<'a>(&self, cx: &'a App) -> Option<&'a Profile> {
        AppServices::global(cx).profiles.find(&self.profile_id)
    }

    fn can_continue(&self, cx: &App) -> bool {
        match self.current() {
            Step::Identity => {
                !trimmed(&self.profile_name, cx).is_empty()
                    && !trimmed(&self.author_name, cx).is_empty()
                    && trimmed(&self.author_email, cx).contains('@')
            }
            _ => true,
        }
    }

    /// Saves the steps that edit locally; the others save on every change.
    fn commit_step(&mut self, cx: &mut Context<Self>) {
        let Some(mut profile) = self.profile(cx).cloned() else {
            return;
        };
        let before = profile.clone();
        match self.current() {
            Step::Identity => {
                profile.name = trimmed(&self.profile_name, cx);
                profile.author_name = trimmed(&self.author_name, cx);
                profile.author_email = trimmed(&self.author_email, cx);
                profile.color = self.color;
            }
            Step::Keys => {
                profile.ssh_key_path = match &self.ssh_choice {
                    SshChoice::Agent => None,
                    SshChoice::Key(path) => Some(path.clone()),
                };
            }
            _ => return,
        }
        if profile == before {
            return;
        }
        AppServices::update_profiles(cx, |profiles, _| {
            if let Some(stored) = profiles.find_mut(&profile.id) {
                *stored = profile;
            }
        });
    }

    fn go(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        if self.closing {
            return;
        }
        let from = self.current();
        if delta > 0 {
            if self.step + 1 >= STEPS.len() || !self.can_continue(cx) {
                return;
            }
            self.commit_step(cx);
            record_step(from, OnboardingAction::Next, cx);
            self.step += 1;
            self.direction = 1.0;
        } else {
            if self.step == 0 {
                return;
            }
            record_step(from, OnboardingAction::Back, cx);
            self.step -= 1;
            self.direction = -1.0;
        }
        record_step(self.current(), OnboardingAction::Shown, cx);
        self.generation += 1;
        if self.current() == Step::Identity {
            // The signing setup can change the email ("Use …") after this
            // step saved it.
            if let Some(email) = self.profile(cx).map(|profile| profile.author_email.clone())
                && email != trimmed(&self.author_email, cx)
            {
                self.author_email
                    .update(cx, |input, cx| input.set_value(email, window, cx));
            }
            let input = if trimmed(&self.author_name, cx).is_empty() {
                &self.author_name
            } else {
                &self.profile_name
            };
            input.update(cx, |input, cx| input.focus(window, cx));
        } else {
            self.focus_handle.focus(window, cx);
        }
        cx.notify();
    }

    fn continue_or_finish(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.step + 1 < STEPS.len() {
            self.go(1, window, cx);
        } else {
            self.finish(FinishAction::None, cx);
        }
    }

    /// "Skip setup": finishes from whichever step is showing.
    fn skip(&mut self, cx: &mut Context<Self>) {
        if self.closing {
            return;
        }
        record_step(self.current(), OnboardingAction::Skip, cx);
        self.finish(FinishAction::None, cx);
    }

    fn finish(&mut self, action: FinishAction, cx: &mut Context<Self>) {
        if self.closing {
            return;
        }
        if self.can_continue(cx) {
            self.commit_step(cx);
        }
        AppServices::update_state(cx, |state| state.onboarding_completed = true);
        if self.current() == Step::Start {
            // The Start step shows the Privacy switch; skipping past it
            // leaves the one-time notice to the workspace.
            telemetry::mark_notice_seen(cx);
        }
        let duration_s = cx
            .try_global::<FirstShown>()
            .map_or(0, |first_shown| first_shown.0.elapsed().as_secs());
        telemetry::record(cx, Event::OnboardingFinished { duration_s });
        self.closing = true;
        if cx.reduce_motion() {
            cx.emit(OnboardingEvent::Finished(action));
        } else {
            // Let the card fade out before the workspace replaces it.
            self.finish_task = cx.spawn(async move |this, cx| {
                cx.background_executor().timer(ms(240)).await;
                this.update(cx, |_, cx| cx.emit(OnboardingEvent::Finished(action)))
                    .log_err();
            });
        }
        cx.notify();
    }

    fn choose_ssh_key(&mut self, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Use".into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = paths.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            this.update(cx, |this, cx| {
                this.ssh_choice = SshChoice::Key(path);
                cx.notify();
            })
            .log_err();
        })
        .detach();
    }

    fn choose_clone_directory(&mut self, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Choose".into()),
        });
        let profile_id = self.profile_id.clone();
        cx.spawn(async move |_, cx| {
            let Ok(Ok(Some(paths))) = paths.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            cx.update(|cx| {
                AppServices::update_profiles(cx, |profiles, _| {
                    if let Some(profile) = profiles.find_mut(&profile_id) {
                        profile.clone_directory = Some(path);
                    }
                })
            });
        })
        .detach();
    }

    fn render_header(&self, step: Step, cx: &App) -> AnyElement {
        let title = div().text_2xl().font_semibold().child(step.title());
        let subtitle = div()
            .text_sm()
            .text_color(cx.theme().muted_foreground)
            .child(step.subtitle());
        if step == Step::Welcome {
            return v_flex()
                .items_center()
                .text_center()
                .gap_2()
                .child(brand::animated_mark("onboarding-mark", px(96.)))
                .child(title)
                .child(subtitle)
                .into_any_element();
        }
        let (icon, color) = step.tile();
        v_flex()
            .gap_2()
            .child(div().pb_1().child(ui::icon_tile(icon, color, px(44.), cx)))
            .child(title)
            .child(subtitle)
            .into_any_element()
    }

    /// The step's content blocks after the header, each entering in turn.
    fn render_blocks(&self, step: Step, cx: &mut Context<Self>) -> Vec<AnyElement> {
        match step {
            Step::Welcome => self.render_welcome(cx),
            Step::Git => self.render_git(cx),
            Step::Identity => self.render_identity(cx),
            Step::GitHub => self.render_github(cx),
            Step::Keys => self.render_keys(cx),
            Step::Appearance => self.render_appearance(cx),
            Step::Workflow => self.render_workflow(cx),
            Step::Start => self.render_start(cx),
        }
    }

    fn render_welcome(&self, cx: &App) -> Vec<AnyElement> {
        [
            (
                IconName::GitGraph,
                0,
                "A commit graph that stays fast on huge histories",
            ),
            (
                IconName::UserRound,
                1,
                "Profiles for every identity you commit as",
            ),
            (
                IconName::Github,
                4,
                "Pull requests, Actions and issues from GitHub, built in",
            ),
        ]
        .into_iter()
        .map(|(icon, color, text)| {
            h_flex()
                .mx_auto()
                .w(px(420.))
                .gap_3()
                .child(ui::icon_tile(icon, color, px(28.), cx))
                .child(div().text_sm().child(text))
                .into_any_element()
        })
        .collect()
    }

    fn render_git(&self, cx: &App) -> Vec<AnyElement> {
        let services = AppServices::global(cx);
        let theme = cx.theme();
        let status = match (&services.git, &services.git_error) {
            (Some(git), _) => h_flex()
                .gap_3()
                .p_4()
                .rounded(theme.radius_lg)
                .border_1()
                .border_color(theme.border)
                .bg(theme.secondary)
                .child(
                    Icon::new(IconName::CircleCheck)
                        .with_size(px(24.))
                        .text_color(theme.success),
                )
                .child(
                    v_flex()
                        .min_w_0()
                        .child(
                            div()
                                .text_sm()
                                .font_semibold()
                                .child(format!("Git {}", git.version())),
                        )
                        .child(
                            div()
                                .text_xs()
                                .font_family(theme.mono_font_family.clone())
                                .text_color(theme.muted_foreground)
                                .truncate()
                                .child(git.program().display().to_string()),
                        ),
                )
                .into_any_element(),
            (None, None) => h_flex()
                .gap_2()
                .child(Spinner::new().small())
                .child(div().text_sm().child("Looking for Git…"))
                .into_any_element(),
            (None, Some(error)) => v_flex()
                .gap_3()
                .child(
                    div()
                        .text_sm()
                        .text_color(theme.danger)
                        .child(error.clone()),
                )
                .child(
                    h_flex()
                        .gap_2()
                        .flex_wrap()
                        .child(
                            Button::new("onboarding-git-choose")
                                .outline()
                                .small()
                                .label("Choose Git…")
                                .on_click(|_, _, cx| choose_git_executable(cx)),
                        )
                        .when(cfg!(target_os = "macos"), |this| {
                            this.child(
                                Button::new("onboarding-git-install")
                                    .outline()
                                    .small()
                                    .label("Install Command Line Tools")
                                    .on_click(|_, _, cx| {
                                        cx.background_spawn(async {
                                            std::process::Command::new("xcode-select")
                                                .arg("--install")
                                                .spawn()
                                                .log_err();
                                        })
                                        .detach()
                                    }),
                            )
                        })
                        .child(
                            Button::new("onboarding-git-download")
                                .ghost()
                                .small()
                                .label("Download Git")
                                .on_click(|_, _, cx| cx.open_url("https://git-scm.com/downloads")),
                        ),
                )
                .into_any_element(),
        };
        vec![status]
    }

    fn render_identity(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let theme = cx.theme();
        let (muted, danger, foreground, border, surface, radius) = (
            theme.muted_foreground,
            theme.danger,
            theme.foreground,
            theme.border,
            theme.secondary,
            theme.radius_lg,
        );
        let field = |label: &'static str, input: Input| {
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_1p5()
                .child(div().text_xs().font_medium().text_color(muted).child(label))
                .child(input)
        };
        let name = trimmed(&self.author_name, cx);
        let email = trimmed(&self.author_email, cx);
        let email_invalid = !email.is_empty() && !email.contains('@');
        let preview_name = if name.is_empty() { "Your Name" } else { &name };
        let profile_name = trimmed(&self.profile_name, cx);
        let preview_profile = if profile_name.is_empty() {
            "Personal"
        } else {
            &profile_name
        };
        let profile_color = lane_color(self.color);
        let preview_email = if email.is_empty() {
            "you@example.com"
        } else {
            &email
        };
        let profile_block = h_flex()
            .gap_4()
            .items_end()
            .child(field(
                "Profile name",
                Input::new(&self.profile_name).id("onboarding-profile-name"),
            ))
            .child(
                h_flex()
                    .gap_1p5()
                    .pb_1p5()
                    .children((0..LANE_COLORS.len() as u8).map(|color| {
                        div()
                            .id(keyed_id("onboarding-color", color.to_string()))
                            .size(px(24.))
                            .rounded_full()
                            .cursor_pointer()
                            .bg(lane_color(color))
                            .when(self.color == color, |this| {
                                this.border_2().border_color(foreground)
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.color = color;
                                cx.notify();
                            }))
                            .test_support()
                    })),
            );
        let author_block = v_flex()
            .gap_1p5()
            .child(
                h_flex()
                    .gap_3()
                    .child(field(
                        "Name",
                        Input::new(&self.author_name).id("onboarding-author-name"),
                    ))
                    .child(field(
                        "Email",
                        Input::new(&self.author_email).id("onboarding-author-email"),
                    )),
            )
            .when(email_invalid, |this| {
                this.child(
                    div()
                        .text_xs()
                        .text_color(danger)
                        .child("Enter an email address containing “@”."),
                )
            });
        let preview =
            h_flex()
                .gap_3()
                .p_3()
                .rounded(radius)
                .border_1()
                .border_color(border)
                .bg(surface)
                .child(graph_view::initials_avatar(
                    preview_name,
                    profile_color,
                    px(32.),
                    cx,
                ))
                .child(
                    v_flex()
                        .min_w_0()
                        .child(
                            div()
                                .text_sm()
                                .font_medium()
                                .truncate()
                                .child(format!("{preview_name} <{preview_email}>")),
                        )
                        .child(
                            h_flex()
                                .gap_1p5()
                                .text_xs()
                                .text_color(muted)
                                .child(div().size(px(8.)).rounded_full().bg(profile_color))
                                .child(div().min_w_0().truncate().child(format!(
                                    "{preview_profile} · Commits will look like this"
                                ))),
                        ),
                );
        vec![
            profile_block.into_any_element(),
            author_block.into_any_element(),
            preview.into_any_element(),
        ]
    }

    fn render_github(&self, cx: &App) -> Vec<AnyElement> {
        let theme = cx.theme();
        let profile_id = self.profile_id.clone();
        let Some(profile) = self.profile(cx) else {
            return Vec::new();
        };
        if let Some(account) = &profile.github {
            let card = h_flex()
                .gap_4()
                .p_4()
                .rounded(theme.radius_lg)
                .border_1()
                .border_color(theme.border)
                .bg(theme.secondary)
                .child(github::profile_avatar(profile, px(48.), cx))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .child(
                            div().text_base().font_semibold().truncate().child(
                                account
                                    .name
                                    .clone()
                                    .unwrap_or_else(|| account.login.clone()),
                            ),
                        )
                        .child(
                            div()
                                .text_sm()
                                .text_color(theme.muted_foreground)
                                .child(format!("@{}", account.login)),
                        )
                        .child(
                            h_flex()
                                .gap_1()
                                .text_xs()
                                .text_color(theme.success)
                                .child(Icon::new(IconName::CircleCheck).xsmall())
                                .child("Connected"),
                        ),
                )
                .child(
                    Button::new("onboarding-github-sign-out")
                        .ghost()
                        .small()
                        .label("Use a Different Account")
                        .on_click(move |_, _, cx| github::sign_out(&profile_id, cx)),
                );
            return vec![card.into_any_element()];
        }
        let browser_id = profile_id.clone();
        let cli_id = profile_id.clone();
        let tiles = h_flex()
            .gap_3()
            .items_stretch()
            .child(ui::action_tile(
                "onboarding-github-browser",
                (IconName::Github, 4),
                "Sign in with browser",
                "Approve Ryft on github.com with a one-time code.".into(),
                None,
                move |_, window, cx| github::open_device_sign_in(browser_id.clone(), window, cx),
                cx,
            ))
            .child(ui::action_tile(
                "onboarding-github-cli",
                (IconName::Terminal, 2),
                "Use GitHub CLI login",
                "Reuse the account you signed in to with gh.".into(),
                None,
                move |_, window, cx| github::sign_in_with_github_cli(cli_id.clone(), window, cx),
                cx,
            ))
            .child(ui::action_tile(
                "onboarding-github-token",
                (IconName::KeyRound, 6),
                "Paste a token",
                "Use a personal access token you created on GitHub.".into(),
                None,
                move |_, window, cx| github::open_token_sign_in(profile_id.clone(), window, cx),
                cx,
            ));
        vec![tiles.into_any_element()]
    }

    fn render_keys(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let theme = cx.theme();
        let (muted, primary, border, surface, radius) = (
            theme.muted_foreground,
            theme.primary,
            theme.border,
            theme.secondary,
            theme.radius_lg,
        );
        let label =
            |text: &'static str| div().text_xs().font_medium().text_color(muted).child(text);
        let mut choices = vec![SshChoice::Agent];
        choices.extend(self.detected_keys.iter().cloned().map(SshChoice::Key));
        if let SshChoice::Key(path) = &self.ssh_choice
            && !self.detected_keys.contains(path)
        {
            choices.push(self.ssh_choice.clone());
        }
        let cards = choices.into_iter().map(|choice| {
            let selected = choice == self.ssh_choice;
            let (key, icon, title, detail): (String, IconName, String, Option<String>) =
                match &choice {
                    SshChoice::Agent => (
                        "agent".into(),
                        IconName::ShieldCheck,
                        "SSH agent and ~/.ssh/config".into(),
                        None,
                    ),
                    SshChoice::Key(path) => (
                        path.display().to_string(),
                        IconName::KeyRound,
                        path.file_name()
                            .map(|name| name.to_string_lossy().into_owned())
                            .unwrap_or_default(),
                        Some(workdir_label(path)),
                    ),
                };
            h_flex()
                .id(keyed_id("ssh-key", key))
                .gap_3()
                .px_3()
                .py_2()
                .rounded(radius)
                .cursor_pointer()
                .bg(surface)
                .when(selected, |this| this.border_2().border_color(primary))
                .when(!selected, |this| this.border_1().border_color(border))
                .child(
                    Icon::new(icon)
                        .small()
                        .text_color(if selected { primary } else { muted }),
                )
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .child(div().text_sm().font_medium().truncate().child(title))
                        .when_some(detail, |this, detail| {
                            this.child(div().text_xs().text_color(muted).truncate().child(detail))
                        }),
                )
                .when(choice == SshChoice::Agent, |this| {
                    this.child(
                        div()
                            .px_1p5()
                            .py_0p5()
                            .rounded_full()
                            .bg(primary.opacity(0.15))
                            .text_xs()
                            .text_color(primary)
                            .child("Recommended"),
                    )
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.ssh_choice = choice.clone();
                    cx.notify();
                }))
                .test_support()
        });
        let ssh = v_flex().gap_2().child(label("SSH")).children(cards).child(
            h_flex().child(
                Button::new("onboarding-ssh-choose")
                    .ghost()
                    .small()
                    .label("Choose another key…")
                    .on_click(cx.listener(|this, _, _, cx| this.choose_ssh_key(cx))),
            ),
        );
        let signing = v_flex()
            .gap_2()
            .child(label("Commit signing"))
            .child(self.signing.clone());
        vec![ssh.into_any_element(), signing.into_any_element()]
    }

    fn render_appearance(&self, cx: &App) -> Vec<AnyElement> {
        let settings = &AppServices::global(cx).settings;
        let label = |text: &'static str| {
            div()
                .text_xs()
                .font_medium()
                .text_color(cx.theme().muted_foreground)
                .child(text)
        };
        vec![
            v_flex()
                .gap_2()
                .child(label("Theme"))
                .child(ui::theme_tiles(
                    settings.appearance,
                    |appearance, window, cx| ui::apply_appearance(appearance, Some(window), cx),
                    cx,
                ))
                .into_any_element(),
            v_flex()
                .gap_2()
                .child(label("Text size"))
                .child(h_flex().child(ui::text_size_control(
                    settings.ui_font_size,
                    |size, window, cx| ui::apply_text_size(size, Some(window), cx),
                )))
                .into_any_element(),
        ]
    }

    fn render_workflow(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let services = AppServices::global(cx);
        let settings = services.settings.clone();
        let clone_directory = self
            .profile(cx)
            .and_then(|profile| profile.clone_directory.clone())
            .unwrap_or_else(|| dialogs::default_clone_parent(cx));
        let danger = cx.theme().danger;
        let branch_error = self.branch_error.clone();
        let fetching = ui::card(
            "onboarding-fetching",
            None,
            vec![
                ui::setting_row(
                    "Clone into",
                    Some(workdir_label(&clone_directory).into()),
                    Button::new("onboarding-clone-choose")
                        .outline()
                        .small()
                        .label("Choose…")
                        .on_click(cx.listener(|this, _, _, cx| this.choose_clone_directory(cx))),
                    cx,
                ),
                ui::setting_row(
                    "Fetch when opening a repository",
                    None,
                    Switch::new("onboarding-fetch-on-open")
                        .checked(settings.fetch_on_open)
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
                    None,
                    ui::segmented(
                        "auto-fetch",
                        &[
                            (0, "0", "Off"),
                            (5, "5", "5 min"),
                            (15, "15", "15 min"),
                            (30, "30", "30 min"),
                        ],
                        settings.auto_fetch_minutes,
                        |minutes, _, cx| {
                            AppServices::update_settings(cx, |settings| {
                                settings.auto_fetch_minutes = minutes
                            })
                        },
                    ),
                    cx,
                ),
            ],
        );
        let defaults = ui::card(
            "onboarding-defaults",
            None,
            vec![
                ui::setting_row(
                    "Pull",
                    Some(ui::pull_mode_explanation(settings.pull_mode).into()),
                    ui::segmented(
                        "pull-mode",
                        &ui::PULL_MODE_OPTIONS,
                        settings.pull_mode,
                        |mode, _, cx| {
                            AppServices::update_settings(cx, |settings| settings.pull_mode = mode)
                        },
                    ),
                    cx,
                ),
                ui::setting_row(
                    "Default branch for new repositories",
                    None,
                    v_flex()
                        .w(px(160.))
                        .gap_1()
                        .child(
                            Input::new(&self.default_branch)
                                .id("onboarding-default-branch")
                                .small(),
                        )
                        .when_some(branch_error, |this, error| {
                            this.child(div().text_xs().text_color(danger).child(error))
                        }),
                    cx,
                ),
            ],
        );
        vec![fetching.into_any_element(), defaults.into_any_element()]
    }

    /// One row, so it fits on the Start step without scrolling: finishing
    /// from there is what lets Ryft send usage data.
    fn render_privacy(&self, cx: &App) -> AnyElement {
        let blocked = telemetry::blocker(cx).is_some();
        let enabled = AppServices::global(cx).settings.telemetry;
        ui::card(
            "onboarding-privacy",
            None,
            vec![ui::setting_row(
                "Share anonymous usage data",
                Some(telemetry::switch_description(cx).into()),
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("onboarding-telemetry-info")
                            .ghost()
                            .small()
                            .label("What Ryft collects")
                            .on_click(|_, _, cx| cx.open_url(ryft_telemetry::INFO_URL)),
                    )
                    .child(
                        Switch::new("onboarding-telemetry")
                            .checked(enabled && !blocked)
                            .disabled(blocked)
                            .on_change(|checked: &bool, _, cx| {
                                let checked = *checked;
                                AppServices::update_settings(cx, |settings| {
                                    settings.telemetry = checked
                                })
                            }),
                    ),
                cx,
            )],
        )
        .into_any_element()
    }

    fn render_start(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let services = AppServices::global(cx);
        let theme = cx.theme();
        let (muted, border, surface, radius, hover) = (
            theme.muted_foreground,
            theme.border,
            theme.secondary,
            theme.radius_lg,
            theme.list_hover,
        );
        let mut blocks = Vec::new();
        if let Some(profile) = self.profile(cx) {
            let theme_name = match services.settings.appearance {
                Appearance::Dark => "Dark theme",
                Appearance::Light => "Light theme",
                Appearance::System => "Matches the system theme",
            };
            let github = profile.github.as_ref().map_or_else(
                || "GitHub not connected".to_string(),
                |account| format!("@{}", account.login),
            );
            blocks.push(
                h_flex()
                    .gap_3()
                    .p_4()
                    .rounded(radius)
                    .border_1()
                    .border_color(border)
                    .bg(surface)
                    .child(github::profile_avatar(profile, px(40.), cx))
                    .child(
                        v_flex()
                            .min_w_0()
                            .child(div().text_sm().font_semibold().truncate().child(format!(
                                "{} <{}>",
                                profile.author_name, profile.author_email
                            )))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted)
                                    .truncate()
                                    .child(format!("{} · {github} · {theme_name}", profile.name)),
                            ),
                    )
                    .into_any_element(),
            );
        }
        let tile = |id: &'static str,
                    icon: IconName,
                    color: u8,
                    title: &'static str,
                    description: &'static str,
                    action: FinishAction| {
            ui::action_tile(
                id,
                (icon, color),
                title,
                description.into(),
                None,
                cx.listener(move |this, _, _, cx| this.finish(action.clone(), cx)),
                cx,
            )
        };
        blocks.push(
            h_flex()
                .gap_3()
                .items_stretch()
                .child(tile(
                    "onboarding-open",
                    IconName::FolderOpen,
                    4,
                    "Open",
                    "A folder that's already a Git repository",
                    FinishAction::Open,
                ))
                .child(tile(
                    "onboarding-clone",
                    IconName::CloudDownload,
                    1,
                    "Clone",
                    "From GitHub or any URL",
                    FinishAction::Clone,
                ))
                .child(tile(
                    "onboarding-init",
                    IconName::FolderPlus,
                    0,
                    "New",
                    "Start a fresh repository",
                    FinishAction::Init,
                ))
                .into_any_element(),
        );
        blocks.push(self.render_privacy(cx));
        let recents: Vec<PathBuf> = services
            .state
            .recent_for(&self.profile_id)
            .iter()
            .map(|recent| recent.path.clone())
            .filter(|path| path.exists())
            .take(4)
            .collect();
        if !recents.is_empty() {
            blocks.push(
                v_flex()
                    .gap_0p5()
                    .child(
                        div()
                            .pb_1()
                            .text_xs()
                            .font_medium()
                            .text_color(muted)
                            .child("Recent repositories"),
                    )
                    .children(recents.into_iter().map(|path| {
                        let name = path
                            .file_name()
                            .map(|name| name.to_string_lossy().into_owned())
                            .unwrap_or_else(|| path.display().to_string());
                        let label = workdir_label(&path);
                        h_flex()
                            .id(keyed_id("onboarding-recent", path.display().to_string()))
                            .gap_2()
                            .px_2()
                            .py_1p5()
                            .rounded(theme.radius)
                            .cursor_pointer()
                            .hover(move |style| style.bg(hover))
                            .child(Icon::new(IconName::FolderGit2).small().text_color(muted))
                            .child(div().text_sm().font_medium().child(name))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_xs()
                                    .text_color(muted)
                                    .child(label),
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.finish(FinishAction::OpenRecent(path.clone()), cx)
                            }))
                            .test_support()
                    }))
                    .into_any_element(),
            );
        }
        blocks
    }

    fn render_footer(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let step = self.current();
        let primary = cx.theme().primary;
        let dots: Vec<Div> = (0..STEPS.len())
            .map(|index| {
                let width = transition(
                    keyed_id("onboarding-dot", index.to_string()),
                    if index == self.step { 24. } else { 8. },
                    Transition::new(ms(280)),
                    window,
                    cx,
                );
                let opacity = transition(
                    keyed_id("onboarding-dot-opacity", index.to_string()),
                    if index <= self.step { 1.0 } else { 0.25 },
                    Transition::new(ms(280)),
                    window,
                    cx,
                );
                div()
                    .h(px(8.))
                    .w(px(width))
                    .rounded_full()
                    .bg(primary.opacity(opacity))
            })
            .collect();
        let services = AppServices::global(cx);
        let signed_in = self
            .profile(cx)
            .is_some_and(|profile| profile.github.is_some());
        let primary_button = if step == Step::Start {
            Button::new("onboarding-finish")
                .primary()
                .label("Start Using Ryft")
                .on_click(cx.listener(|this, _, _, cx| this.finish(FinishAction::None, cx)))
        } else {
            let label = match step {
                Step::Welcome => "Get Started",
                Step::Git if services.git.is_none() => "Continue Without Git",
                Step::GitHub if !signed_in => "Skip for Now",
                _ => "Continue",
            };
            Button::new("onboarding-continue")
                .primary()
                .label(label)
                .disabled(!self.can_continue(cx))
                .on_click(cx.listener(|this, _, window, cx| this.go(1, window, cx)))
        };
        h_flex()
            .flex_none()
            .px_6()
            .py_4()
            .border_t_1()
            .border_color(cx.theme().border)
            .items_center()
            .child(h_flex().w(px(180.)).when(self.step > 0, |this| {
                this.child(
                    Button::new("onboarding-back")
                        .ghost()
                        .label("Back")
                        .on_click(cx.listener(|this, _, window, cx| this.go(-1, window, cx))),
                )
            }))
            .child(h_flex().flex_1().justify_center().gap_1p5().children(dots))
            .child(h_flex().w(px(180.)).justify_end().child(primary_button))
            .into_any_element()
    }
}

fn record_step(step: Step, action: OnboardingAction, cx: &mut App) {
    telemetry::record(
        cx,
        Event::OnboardingStep {
            step: step.telemetry_step(),
            action,
        },
    );
}

/// Wraps one content block in its own delayed fade-and-rise entrance.
fn stagger(
    generation: usize,
    index: usize,
    element: AnyElement,
    window: &mut Window,
    cx: &mut App,
) -> Div {
    let progress = Sequence::new(
        keyed_id("onboarding-block", format!("{generation}-{index}")),
        0.0f32,
    )
    .with_step(
        1.0,
        Transition::new(ms(280))
            .easing(Easing::EaseOut)
            .delay(ms(60 * index as u64)),
    )
    .sample(window, cx)
    .into_value();
    div()
        .opacity(progress)
        .relative()
        .top(px(8. * (1. - progress)))
        .child(element)
}

impl Render for Onboarding {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let step = self.current();
        let shown = Sequence::new(keyed_id("onboarding-card", "enter"), 0.0f32)
            .with_step(1.0, Transition::new(ms(320)).easing(Easing::EaseOut))
            .sample(window, cx)
            .into_value();
        let exit = transition(
            "onboarding-exit",
            if self.closing { 0.0f32 } else { 1.0 },
            Transition::new(ms(220)),
            window,
            cx,
        );
        let visibility = shown * exit;
        let progress = Sequence::new(
            keyed_id("onboarding-step", self.generation.to_string()),
            0.0f32,
        )
        .with_step(1.0, Transition::new(ms(320)).easing(Easing::EaseOut))
        .sample(window, cx)
        .into_value();
        let mut blocks = vec![self.render_header(step, cx)];
        blocks.extend(self.render_blocks(step, cx));
        let generation = self.generation;
        let blocks: Vec<Div> = blocks
            .into_iter()
            .enumerate()
            .map(|(index, block)| stagger(generation, index, block, window, cx))
            .collect();
        let footer = self.render_footer(window, cx);
        let theme = cx.theme();
        div()
            .id("onboarding")
            .key_context("Onboarding")
            .track_focus(&self.focus_handle)
            .size_full()
            .relative()
            .bg(theme.background)
            .text_color(theme.foreground)
            .flex()
            .items_center()
            .justify_center()
            .on_action(cx.listener(|this, _: &OnboardingContinue, window, cx| {
                this.continue_or_finish(window, cx)
            }))
            .child(div().absolute().inset_0().child(brand::backdrop_lanes()))
            .child(
                v_flex()
                    .w(px(640.))
                    .h(px(560.))
                    .popover_style(cx)
                    .rounded(theme.radius_lg)
                    .overflow_hidden()
                    .opacity(visibility)
                    .relative()
                    .top(px(16. * (1. - visibility)))
                    .child(
                        h_flex()
                            .flex_none()
                            .justify_between()
                            .px_6()
                            .pt_5()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(format!("Step {} of {}", self.step + 1, STEPS.len())),
                            )
                            .when(step != Step::Start, |this| {
                                this.child(
                                    Button::new("onboarding-skip")
                                        .ghost()
                                        .xsmall()
                                        .label("Skip setup")
                                        .on_click(cx.listener(|this, _, _, cx| this.skip(cx))),
                                )
                            }),
                    )
                    .child(
                        v_flex()
                            .id("onboarding-body")
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .px_10()
                            .py_4()
                            .child(
                                v_flex()
                                    .id(keyed_id("onboarding-page", step.key()))
                                    .gap_5()
                                    .relative()
                                    .left(px(self.direction * 32. * (1. - progress)))
                                    .opacity(progress)
                                    .children(blocks)
                                    .test_support(),
                            ),
                    )
                    .child(footer),
            )
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use gpui_kit::{
        AnyWindowHandle, AppContext as _, ElementId, TestAppContext,
        test::{TestAppContextExt as _, TestWindowExt as _},
    };
    use ryft_config::{Appearance, SigningFormat};
    use ryft_git::test_support::TestRepo;

    use crate::{
        keyed_id,
        telemetry::{self, test_support::start_with_mock_server},
        workspace::{
            AppServices,
            tests::{init_test_app, open_workspace},
        },
    };

    const TIMEOUT: Duration = Duration::from_secs(30);

    /// A repository with one commit, opened in a workspace that starts on the
    /// setup assistant. Returns the window and the commit's oid.
    async fn start(
        config_dir: &std::path::Path,
        repo: &TestRepo,
        cx: &mut TestAppContext,
    ) -> (AnyWindowHandle, String) {
        cx.executor().allow_parking();
        cx.update(|cx| {
            cx.set_reduce_motion(true);
            init_test_app(config_dir, cx);
            AppServices::update_state(cx, |state| state.onboarding_completed = false);
        });
        repo.write("a.txt", "one\n").unwrap();
        let head = repo.commit_all("Initial").unwrap().to_string();
        let (handle, _) = open_workspace(repo, cx);
        wait_for_page(cx, handle, "welcome").await;
        (handle, head)
    }

    async fn wait_for_page(cx: &mut TestAppContext, handle: AnyWindowHandle, page: &'static str) {
        cx.wait_for(handle, TIMEOUT, |window, _| {
            window.try_find(keyed_id("onboarding-page", page)).is_some()
        })
        .await;
    }

    async fn advance(cx: &mut TestAppContext, handle: AnyWindowHandle, page: &'static str) {
        click(cx, handle, "onboarding-continue");
        wait_for_page(cx, handle, page).await;
    }

    fn click(cx: &mut TestAppContext, handle: AnyWindowHandle, id: impl Into<ElementId>) {
        cx.update_window(handle, |_, window, cx| window.click(id, cx))
            .unwrap();
        cx.run_until_parked();
    }

    async fn wait_for_commit_row(cx: &mut TestAppContext, handle: AnyWindowHandle, head: &str) {
        cx.wait_for(handle, TIMEOUT, |window, _| {
            window
                .try_find(keyed_id("commit-row", head.to_string()))
                .is_some()
        })
        .await;
    }

    #[gpui_kit::test]
    async fn onboarding_walks_through_and_saves(cx: &mut TestAppContext) {
        let config_dir = tempfile::tempdir().unwrap();
        let repo = TestRepo::new().unwrap();
        let (handle, head) = start(config_dir.path(), &repo, cx).await;
        assert!(
            cx.update_window(handle, |_, window, _| {
                window
                    .try_find(keyed_id("commit-row", head.clone()))
                    .is_none()
            })
            .unwrap()
        );

        advance(cx, handle, "git").await;
        advance(cx, handle, "identity").await;
        click(cx, handle, keyed_id("onboarding-color", "3"));
        advance(cx, handle, "github").await;
        advance(cx, handle, "keys").await;

        click(cx, handle, keyed_id("signing-format", "ssh"));
        cx.wait_for(handle, TIMEOUT, |_, cx| {
            AppServices::global(cx)
                .active_profile()
                .signing
                .as_ref()
                .map(|signing| signing.format)
                == Some(SigningFormat::Ssh)
        })
        .await;
        click(cx, handle, keyed_id("signing-format", "off"));
        cx.wait_for(handle, TIMEOUT, |window, _| {
            window.find("onboarding-continue").disabled() != Some(true)
        })
        .await;
        advance(cx, handle, "appearance").await;

        click(cx, handle, keyed_id("theme-tile", "light"));
        assert_eq!(
            cx.update(|cx| AppServices::global(cx).settings.appearance),
            Appearance::Light
        );
        advance(cx, handle, "workflow").await;

        click(cx, handle, keyed_id("auto-fetch", "15"));
        assert_eq!(
            cx.update(|cx| AppServices::global(cx).settings.auto_fetch_minutes),
            15
        );
        advance(cx, handle, "start").await;

        click(cx, handle, "onboarding-finish");
        wait_for_commit_row(cx, handle, &head).await;
        cx.update(|cx| {
            let services = AppServices::global(cx);
            assert!(services.state.onboarding_completed);
            let profile = services.active_profile();
            assert_eq!(profile.color, 3);
            assert_eq!(profile.signing, None);
        });
    }

    #[gpui_kit::test]
    async fn identity_step_requires_a_valid_email(cx: &mut TestAppContext) {
        let config_dir = tempfile::tempdir().unwrap();
        let repo = TestRepo::new().unwrap();
        cx.executor().allow_parking();
        cx.update(|cx| {
            cx.set_reduce_motion(true);
            init_test_app(config_dir.path(), cx);
            AppServices::update_state(cx, |state| state.onboarding_completed = false);
            // The profile loses its email before the assistant reads it.
            AppServices::update_profiles(cx, |profiles, _| {
                for profile in &mut profiles.profiles {
                    profile.author_email = String::new();
                }
            });
        });
        repo.write("a.txt", "one\n").unwrap();
        repo.commit_all("Initial").unwrap();
        let (handle, _) = open_workspace(&repo, cx);
        wait_for_page(cx, handle, "welcome").await;
        advance(cx, handle, "git").await;
        advance(cx, handle, "identity").await;
        cx.wait_for(handle, TIMEOUT, |window, _| {
            window.find("onboarding-continue").disabled() == Some(true)
        })
        .await;

        cx.update_window(handle, |_, window, cx| {
            window.click("onboarding-author-email", cx);
            window.input("ada@example.com", cx);
        })
        .unwrap();
        cx.wait_for(handle, TIMEOUT, |window, _| {
            window.find("onboarding-continue").disabled() != Some(true)
        })
        .await;
        advance(cx, handle, "github").await;
        assert_eq!(
            cx.update(|cx| AppServices::global(cx)
                .active_profile()
                .author_email
                .clone()),
            "ada@example.com"
        );
    }

    #[gpui_kit::test]
    async fn skip_setup_finishes_onboarding(cx: &mut TestAppContext) {
        let config_dir = tempfile::tempdir().unwrap();
        let repo = TestRepo::new().unwrap();
        let (handle, head) = start(config_dir.path(), &repo, cx).await;
        click(cx, handle, "onboarding-skip");
        wait_for_commit_row(cx, handle, &head).await;
        cx.update(|cx| {
            let state = &AppServices::global(cx).state;
            assert!(state.onboarding_completed);
            // Skipping never showed the Privacy switch.
            assert!(!state.telemetry_notice_seen);
        });
    }

    #[gpui_kit::test]
    async fn turning_telemetry_off_in_onboarding_sends_nothing(cx: &mut TestAppContext) {
        let config_dir = tempfile::tempdir().unwrap();
        let repo = TestRepo::new().unwrap();
        cx.executor().allow_parking();
        let server = cx.update(|cx| {
            cx.set_reduce_motion(true);
            init_test_app(config_dir.path(), cx);
            AppServices::update_state(cx, |state| state.onboarding_completed = false);
            start_with_mock_server(cx)
        });
        repo.write("a.txt", "one\n").unwrap();
        let head = repo.commit_all("Initial").unwrap().to_string();
        let (handle, _) = open_workspace(&repo, cx);
        wait_for_page(cx, handle, "welcome").await;
        for page in [
            "git",
            "identity",
            "github",
            "keys",
            "appearance",
            "workflow",
            "start",
        ] {
            advance(cx, handle, page).await;
        }
        assert!(!cx.update(|cx| AppServices::global(cx).state.telemetry_notice_seen));

        // A plain click: the switch has to be visible without scrolling.
        click(cx, handle, "onboarding-telemetry");
        cx.update(|cx| {
            let services = AppServices::global(cx);
            assert!(!services.settings.telemetry);
            assert_eq!(services.state.telemetry_id, None);
        });
        click(cx, handle, "onboarding-finish");
        wait_for_commit_row(cx, handle, &head).await;
        assert!(cx.update(telemetry::tick).is_none());
        assert!(server.requests().is_empty());
    }
}
