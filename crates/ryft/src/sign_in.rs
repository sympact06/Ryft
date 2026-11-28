//! The full-screen sign-in card that locks the workspace until the Ryft
//! website confirms the account is invited.

use std::time::Duration;

use gpui_kit::base::{Easing, Sequence, Transition};
use gpui_kit::component::{
    ActiveTheme as _, Sizable as _, StyledExt as _, ThemeStyled as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    spinner::Spinner,
    v_flex,
};
use gpui_kit::{
    AnyElement, AppContext as _, Context, EventEmitter, FocusHandle, Focusable,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString, Styled as _,
    Task, TestSupportExt as _, Window, div, prelude::FluentBuilder as _, px,
};

use crate::{
    ResultExt as _,
    account::{self, AccountError, DeviceCode, DevicePoll, GateReason},
    brand,
    workspace::AppServices,
};

pub enum SignInEvent {
    Unlocked,
}

enum Phase {
    Idle,
    Requesting,
    Waiting(DeviceCode),
    Finishing,
    Checking,
    Failed {
        message: SharedString,
        not_invited: bool,
        /// Retrying verifies the saved account instead of signing in again.
        from_check: bool,
    },
}

pub struct SignIn {
    focus_handle: FocusHandle,
    reason: GateReason,
    phase: Phase,
    task: Task<()>,
}

impl EventEmitter<SignInEvent> for SignIn {}

impl Focusable for SignIn {
    fn focus_handle(&self, _: &gpui_kit::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

/// The website's host, as the user sees it in the browser.
fn host(base_url: &str) -> &str {
    base_url
        .trim_start_matches("https://")
        .trim_start_matches("http://")
}

impl SignIn {
    pub fn new(reason: GateReason, cx: &mut Context<Self>) -> Self {
        let mut sign_in = Self {
            focus_handle: cx.focus_handle(),
            reason: GateReason::SignIn,
            phase: Phase::Idle,
            task: Task::ready(()),
        };
        sign_in.set_reason(reason, cx);
        sign_in
    }

    pub fn set_reason(&mut self, reason: GateReason, cx: &mut Context<Self>) {
        self.reason = reason;
        self.task = Task::ready(());
        if self.reason == GateReason::Reconnect {
            self.start_check(cx);
        } else {
            self.phase = Phase::Idle;
        }
        cx.notify();
    }

    fn fail(&mut self, message: impl Into<SharedString>, cx: &mut Context<Self>) {
        crate::telemetry::error_shown(ryft_telemetry::event::ErrorArea::Account, None, cx);
        self.phase = Phase::Failed {
            message: message.into(),
            not_invited: false,
            from_check: false,
        };
        cx.notify();
    }

    fn start_sign_in(&mut self, cx: &mut Context<Self>) {
        self.phase = Phase::Requesting;
        cx.notify();
        let base = AppServices::global(cx).account.base_url.clone();
        let request_base = base.clone();
        let request =
            cx.background_spawn(async move { account::request_device_code(&request_base) });
        self.task = cx.spawn(async move |this, cx| {
            let code = match request.await {
                Ok(code) => code,
                Err(error) => {
                    this.update(cx, |this, cx| this.fail(error.to_string(), cx))
                        .log_err();
                    return;
                }
            };
            let mut interval = code.interval.max(1);
            if this
                .update(cx, |this, cx| {
                    cx.open_url(&code.verification_uri_complete);
                    this.phase = Phase::Waiting(code.clone());
                    cx.notify();
                })
                .is_err()
            {
                return;
            }
            let token = loop {
                cx.background_executor()
                    .timer(Duration::from_secs(interval))
                    .await;
                let poll_base = base.clone();
                let device_code = code.device_code.clone();
                let poll = cx
                    .background_spawn(async move {
                        account::poll_device_code(&poll_base, &device_code)
                    })
                    .await;
                let phase = match poll {
                    Ok(DevicePoll::Pending) => continue,
                    Ok(DevicePoll::SlowDown(seconds)) => {
                        interval = seconds.max(1);
                        continue;
                    }
                    Ok(DevicePoll::Authorized(token)) => break token,
                    Ok(DevicePoll::Expired) => failed("The sign-in link expired. Try again."),
                    Ok(DevicePoll::Denied) => failed("Ryft wasn't allowed on this computer."),
                    Ok(DevicePoll::NotInvited) => Phase::Failed {
                        message: "This GitHub account isn't invited to the Ryft beta yet. We'll let you know when it's your turn.".into(),
                        not_invited: true,
                        from_check: false,
                    },
                    Err(error) => failed(error.to_string()),
                };
                this.update(cx, |this, cx| {
                    this.phase = phase;
                    cx.notify();
                })
                .log_err();
                return;
            };
            let Ok(finish) = this.update(cx, |this, cx| {
                this.phase = Phase::Finishing;
                cx.notify();
                account::finish_sign_in(token, cx)
            }) else {
                return;
            };
            let result = finish.await;
            this.update(cx, |this, cx| match result {
                Ok(()) => cx.emit(SignInEvent::Unlocked),
                Err(error) => this.fail(error.to_string(), cx),
            })
            .log_err();
        });
    }

    fn start_check(&mut self, cx: &mut Context<Self>) {
        self.phase = Phase::Checking;
        cx.notify();
        let verify = account::verify(cx);
        self.task = cx.spawn(async move |this, cx| {
            let result = verify.await;
            this.update(cx, |this, cx| {
                match result {
                    Ok(()) => {
                        cx.emit(SignInEvent::Unlocked);
                        return;
                    }
                    Err(AccountError::SignedOut) => {
                        this.reason =
                            GateReason::Revoked(AccountError::SignedOut.to_string().into());
                        this.phase = Phase::Idle;
                    }
                    Err(AccountError::NotInvited(message)) => {
                        this.reason = GateReason::Revoked(message.into());
                        this.phase = Phase::Idle;
                    }
                    Err(_) => {
                        let host = host(&AppServices::global(cx).account.base_url).to_string();
                        this.phase = Phase::Failed {
                            message: format!(
                                "Ryft couldn't reach {host}. Ryft confirms your beta access at least once every 7 days; connect to the internet and try again."
                            )
                            .into(),
                            not_invited: false,
                            from_check: true,
                        };
                    }
                }
                cx.notify();
            })
            .log_err();
        });
    }

    fn use_different_account(&mut self, cx: &mut Context<Self>) {
        account::forget(cx);
        self.reason = GateReason::SignIn;
        self.task = Task::ready(());
        self.phase = Phase::Idle;
        cx.notify();
    }

    fn cancel(&mut self, cx: &mut Context<Self>) {
        self.task = Task::ready(());
        self.phase = Phase::Idle;
        cx.notify();
    }

    fn render_phase(&self, cx: &mut Context<Self>) -> AnyElement {
        let base_url = AppServices::global(cx).account.base_url.clone();
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let waiting_row = |label: &'static str| {
            h_flex()
                .gap_2()
                .text_sm()
                .text_color(muted)
                .child(Spinner::new().xsmall())
                .child(label)
                .into_any_element()
        };
        let body = |text: SharedString| div().text_sm().text_center().text_color(muted).child(text);
        match &self.phase {
            Phase::Idle => v_flex()
                .w_full()
                .gap_4()
                .items_center()
                .when_some(
                    match &self.reason {
                        GateReason::Revoked(message) => Some(message.clone()),
                        _ => None,
                    },
                    |this, message| {
                        this.child(
                            div()
                                .text_sm()
                                .text_center()
                                .text_color(theme.warning)
                                .child(message),
                        )
                    },
                )
                .child(body(
                    "Ryft is in closed beta. Sign in with your Ryft account to start; it takes one click in your browser."
                        .into(),
                ))
                .child(
                    Button::new("sign-in-start")
                        .primary()
                        .w_full()
                        .label("Sign In with Ryft")
                        .on_click(cx.listener(|this, _, _, cx| this.start_sign_in(cx))),
                )
                .child(
                    Button::new("sign-in-join")
                        .ghost()
                        .small()
                        .label("Not invited yet? Join the waitlist")
                        .on_click(move |_, _, cx| cx.open_url(&base_url)),
                )
                .into_any_element(),
            Phase::Requesting => waiting_row("Contacting Ryft…"),
            Phase::Finishing => waiting_row("Signing in…"),
            Phase::Checking => waiting_row("Checking your beta access…"),
            Phase::Waiting(code) => {
                let url = code.verification_uri_complete.clone();
                v_flex()
                    .w_full()
                    .gap_4()
                    .items_center()
                    .child(body(
                        format!(
                            "Your browser opened {}. Check that it shows this code, then choose Allow.",
                            host(&base_url)
                        )
                        .into(),
                    ))
                    .child(
                        div()
                            .id("sign-in-code")
                            .px_5()
                            .py_2()
                            .rounded(theme.radius)
                            .bg(theme.secondary)
                            .font_family(theme.mono_font_family.clone())
                            .text_2xl()
                            .child(code.user_code.clone())
                            .test_support(),
                    )
                    .child(waiting_row("Waiting for you to allow Ryft…"))
                    .child(
                        Button::new("sign-in-open-browser")
                            .outline()
                            .w_full()
                            .label("Open Browser Again")
                            .on_click(move |_, _, cx| cx.open_url(&url)),
                    )
                    .child(
                        Button::new("sign-in-cancel")
                            .ghost()
                            .small()
                            .label("Cancel")
                            .on_click(cx.listener(|this, _, _, cx| this.cancel(cx))),
                    )
                    .into_any_element()
            }
            Phase::Failed {
                message,
                not_invited,
                from_check,
            } => {
                let from_check = *from_check;
                v_flex()
                    .w_full()
                    .gap_4()
                    .items_center()
                    .child(
                        div()
                            .text_sm()
                            .text_center()
                            .text_color(theme.danger)
                            .child(message.clone()),
                    )
                    .child(
                        Button::new("sign-in-retry")
                            .primary()
                            .w_full()
                            .label("Try Again")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if from_check {
                                    this.start_check(cx);
                                } else {
                                    this.start_sign_in(cx);
                                }
                            })),
                    )
                    .when(*not_invited, |this| {
                        this.child(
                            Button::new("sign-in-waitlist")
                                .outline()
                                .w_full()
                                .label("Open Waitlist")
                                .on_click(move |_, _, cx| {
                                    cx.open_url(&format!("{base_url}/waitlist"))
                                }),
                        )
                    })
                    .into_any_element()
            }
        }
    }
}

fn failed(message: impl Into<SharedString>) -> Phase {
    Phase::Failed {
        message: message.into(),
        not_invited: false,
        from_check: false,
    }
}

impl Render for SignIn {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let shown = Sequence::new("sign-in-card", 0.0f32)
            .with_step(
                1.0,
                Transition::new(Duration::from_millis(320)).easing(Easing::EaseOut),
            )
            .sample(window, cx)
            .into_value();
        let title = if self.reason == GateReason::Reconnect {
            "Reconnect to Ryft"
        } else {
            "Sign in to Ryft"
        };
        let content = self.render_phase(cx);
        let switch_account =
            self.reason == GateReason::Reconnect && !matches!(self.phase, Phase::Waiting(_));
        let switch_button = switch_account.then(|| {
            Button::new("sign-in-switch-account")
                .ghost()
                .small()
                .label("Use a Different Account")
                .on_click(cx.listener(|this, _, _, cx| this.use_different_account(cx)))
        });
        let theme = cx.theme();
        div()
            .id("sign-in")
            .track_focus(&self.focus_handle)
            .size_full()
            .relative()
            .bg(theme.background)
            .text_color(theme.foreground)
            .flex()
            .items_center()
            .justify_center()
            .child(div().absolute().inset_0().child(brand::backdrop_lanes()))
            .child(
                v_flex()
                    .w(px(440.))
                    .popover_style(cx)
                    .rounded(theme.radius_lg)
                    .p_8()
                    .gap_5()
                    .items_center()
                    .opacity(shown)
                    .relative()
                    .top(px(16. * (1. - shown)))
                    .child(brand::animated_mark("sign-in-mark", px(72.)))
                    .child(div().text_xl().font_semibold().text_center().child(title))
                    .child(content)
                    .children(switch_button),
            )
            .test_support()
    }
}
