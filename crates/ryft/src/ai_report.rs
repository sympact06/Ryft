//! Error reports for failed AI drafts. A report includes the provider's raw
//! reply, which can contain the user's code, so it only leaves the computer
//! after the user has read the exact text and pressed Send Report.

use std::{sync::Arc, time::Duration};

use gpui_kit::component::{ActiveTheme as _, WindowExt as _, notification::Notification, v_flex};
use gpui_kit::{
    App, AppContext as _, InteractiveElement as _, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, TestSupportExt as _, Window,
    base::TestTextExt as _, div, px,
};
use ryft_ai::{AiError, DraftKind};
use ryft_telemetry::event::ModelName;
use serde::Serialize;

use crate::{ResultExt as _, dialogs::dialog_buttons, workspace::AppServices};

/// Where reports go; `RYFT_AI_REPORT_URL` overrides it.
pub(crate) const ENDPOINT: &str = "https://ryft.accesshlabs.com/api/ai-reports";

/// The website's limit for Ryft's own error description.
const MAX_ERROR_CHARS: usize = 1024;

/// The exact JSON the user reviews; sending posts this text unchanged.
pub(crate) struct ErrorReport {
    text: SharedString,
}

#[derive(Serialize)]
struct Payload<'a> {
    schema: u32,
    report_id: String,
    app_version: &'static str,
    os: &'static str,
    arch: &'static str,
    kind: &'static str,
    model: &'a str,
    category: &'static str,
    error: String,
    status: Option<u16>,
    request_id: Option<&'a str>,
    diagnostics: Diagnostics<'a>,
    response: &'a str,
}

#[derive(Serialize)]
struct Diagnostics<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    check: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    content_type: Option<&'static str>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    event_types: Vec<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    events: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    provider_code: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    incomplete_reason: Option<&'a str>,
}

impl ErrorReport {
    /// `None` when the failure kept no reply: there is nothing to report
    /// beyond what usage data already holds.
    pub(crate) fn new(
        task: DraftKind,
        model: &str,
        error: &AiError,
        details: &str,
    ) -> Option<ErrorReport> {
        let reply = error.reply.as_ref()?;
        let diagnostics = &error.diagnostics;
        let payload = Payload {
            schema: 1,
            report_id: uuid::Uuid::new_v4().to_string(),
            app_version: env!("CARGO_PKG_VERSION"),
            os: std::env::consts::OS,
            arch: std::env::consts::ARCH,
            kind: match task {
                DraftKind::CommitMessage => "commit_message",
                DraftKind::PullRequest => "pull_request",
                #[cfg(feature = "compose-commits-preview")]
                DraftKind::CommitPlan => "commit_plan",
            },
            model: if ModelName::is_valid(model) {
                model
            } else {
                "unknown"
            },
            category: error.category.telemetry_kind(),
            error: details.chars().take(MAX_ERROR_CHARS).collect(),
            status: error.status,
            request_id: error.request_id.as_deref(),
            diagnostics: Diagnostics {
                check: diagnostics.check,
                content_type: diagnostics.content_type,
                event_types: diagnostics.event_types.iter().map(String::as_str).collect(),
                events: (diagnostics.events > 0).then_some(diagnostics.events),
                bytes: Some(diagnostics.bytes).filter(|bytes| *bytes > 0),
                provider_code: diagnostics.provider_code.as_deref(),
                incomplete_reason: diagnostics.incomplete_reason.as_deref(),
            },
            response: reply.as_str(),
        };
        let text = serde_json::to_string_pretty(&payload).ok()?;
        Some(ErrorReport { text: text.into() })
    }
}

pub(crate) fn endpoint() -> String {
    std::env::var("RYFT_AI_REPORT_URL")
        .ok()
        .filter(|url| !url.trim().is_empty())
        .unwrap_or_else(|| ENDPOINT.to_string())
}

/// Shows the report as it will be sent; nothing leaves until Send Report.
pub(crate) fn open(report: Arc<ErrorReport>, window: &mut Window, cx: &mut App) {
    window.open_dialog(cx, move |dialog, _, cx| {
        let send = report.clone();
        dialog
            .title("Send Error Report")
            .w(px(640.))
            .child(
                v_flex()
                    .gap_3()
                    .child(div().text_sm().child(
                        "This report goes to the Ryft team so we can fix AI drafts. It includes \
                         ChatGPT’s raw reply, which can contain parts of your code. Reports are \
                         deleted after 30 days.",
                    ))
                    .child(
                        div()
                            .id("ai-report-preview")
                            .max_h(px(320.))
                            .overflow_y_scroll()
                            .p_2()
                            .rounded_md()
                            .border_1()
                            .border_color(cx.theme().border)
                            .font_family(cx.theme().mono_font_family.clone())
                            .text_xs()
                            .child(report.text.clone().test_text(report.text.clone()))
                            .test_support(),
                    ),
            )
            .footer(dialog_buttons("Send Report"))
            .on_ok(move |_, window, cx| {
                submit(send.clone(), window, cx);
                true
            })
    });
}

fn submit(report: Arc<ErrorReport>, window: &mut Window, cx: &mut App) {
    let endpoint = AppServices::global(cx).ai_report_url.clone();
    let handle = window.window_handle();
    let task = cx.background_spawn(async move { post(&endpoint, &report.text) });
    cx.spawn(async move |cx| {
        let result = task.await;
        handle
            .update(cx, |_, window, cx| match result {
                Ok(()) => window.push_notification("Report sent. Thank you.", cx),
                Err(error) => window.push_notification(Notification::error(error), cx),
            })
            .log_err();
    })
    .detach();
}

/// Posts the reviewed text. Blocks; run it off the main thread. Carries no
/// cookies, credentials or usage-data id.
fn post(endpoint: &str, text: &str) -> Result<(), String> {
    let agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .max_redirects(0)
        .timeout_global(Some(Duration::from_secs(30)))
        .user_agent(concat!("Ryft/", env!("CARGO_PKG_VERSION")))
        .build()
        .new_agent();
    let response = agent
        .post(endpoint)
        .content_type("application/json")
        .send(text)
        .map_err(|_| "Couldn’t reach the Ryft website. Try again later.".to_string())?;
    let status = response.status().as_u16();
    if (200..300).contains(&status) {
        Ok(())
    } else {
        Err(format!(
            "The Ryft website didn’t accept the report (HTTP {status})."
        ))
    }
}
