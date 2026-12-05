use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    fmt,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use gpui_kit::component::{
    Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    h_flex,
};
use gpui_kit::{
    App, AppContext as _, ClipboardItem, IntoElement, ParentElement as _, SharedString,
    Styled as _, Task, prelude::FluentBuilder as _,
};
use ryft_ai::{AiError, DraftKind, ErrorCategory, RawReply};
use ryft_telemetry::event::{AiDraftFinished, AiDraftKind, Event, ModelName, Name, Outcome};

use crate::{
    ai_report::{self, ErrorReport},
    chatgpt_settings, telemetry,
    workspace::AppServices,
};

pub(crate) fn draft_failure(error: AiError) -> SharedString {
    // AiError includes only validated diagnostic metadata, not provider bodies.
    tracing::debug!(error = %error, "ChatGPT draft generation failed");
    match error.category {
        ErrorCategory::Authentication => "Sign in again to ChatGPT in Settings → Profiles.",
        ErrorCategory::Storage => "Ryft couldn’t access local storage for this ChatGPT account.",
        ErrorCategory::Permission => "This ChatGPT account can’t generate drafts.",
        ErrorCategory::Limit => {
            "ChatGPT’s usage limit was reached. Check Manage usage in Settings."
        }
        ErrorCategory::Connection => "Couldn’t reach ChatGPT. Check your connection and try again.",
        ErrorCategory::Timeout => "ChatGPT took too long to respond. Try again.",
        ErrorCategory::Unavailable => "ChatGPT is temporarily unavailable. Try again later.",
        ErrorCategory::Cancelled => "Draft generation was cancelled.",
        ErrorCategory::Rejected => "ChatGPT rejected the request.",
        ErrorCategory::Incomplete => "ChatGPT stopped before finishing. Try again.",
        ErrorCategory::InvalidResponse => "ChatGPT sent a response Ryft couldn’t read. Try again.",
        ErrorCategory::InvalidDraft => "ChatGPT’s reply wasn’t a valid draft. Try again.",
        ErrorCategory::TooLarge => "ChatGPT’s response was too large.",
    }
    .into()
}

/// What Copy Error and Send Report carry for a failed draft.
#[derive(Clone)]
pub(crate) struct ErrorInfo {
    details: SharedString,
    report: Option<Arc<ErrorReport>>,
}

/// Copy Error, and Send Report when the failure kept the provider's reply.
pub(crate) fn error_actions(prefix: &'static str, info: ErrorInfo) -> impl IntoElement {
    let ErrorInfo { details, report } = info;
    h_flex()
        .flex_shrink_0()
        .gap_1()
        .child(
            Button::new(SharedString::from(format!("{prefix}-copy-error")))
                .xsmall()
                .ghost()
                .label("Copy Error")
                .tooltip("Copies the model, status and request ID. Your changes aren’t included.")
                .on_click(move |_, window, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(details.to_string()));
                    window.push_notification("Error copied", cx);
                }),
        )
        .when_some(report, |row, report| {
            row.child(
                Button::new(SharedString::from(format!("{prefix}-send-report")))
                    .xsmall()
                    .ghost()
                    .label("Send Report…")
                    .tooltip("Shows what will be sent first. It can include parts of your code.")
                    .on_click(move |_, window, cx| ai_report::open(report.clone(), window, cx)),
            )
        })
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Provider {
    registration: String,
    model: String,
    revision: u64,
}

impl Provider {
    pub(crate) fn billing(&self) -> SharedString {
        format!("Using ChatGPT plan · {}", self.model).into()
    }

    /// Copy Error's text holds no staged changes or credentials; the report
    /// holds the provider's reply and is only sent after review.
    pub(crate) fn failure_info<E: fmt::Display>(
        &self,
        task: DraftKind,
        failure: &Failure<E>,
    ) -> ErrorInfo {
        let (error, description) = match failure {
            Failure::Provider(error) => (Cow::Borrowed(error), error.to_string()),
            Failure::Draft { error, reply } => {
                let mut invalid = invalid_draft(reply);
                invalid.reply = Some(RawReply::new(reply.as_bytes()));
                (Cow::Owned(invalid), error.to_string())
            }
        };
        let details: SharedString = format!(
            "Ryft {} · ChatGPT plan · {} · {description}",
            env!("CARGO_PKG_VERSION"),
            self.model
        )
        .into();
        let report = ErrorReport::new(task, &self.model, &error, &details).map(Arc::new);
        ErrorInfo { details, report }
    }

    pub(crate) fn configured(cx: &App) -> bool {
        AppServices::global(cx).active_profile().ai.enabled
    }

    pub(crate) fn active(cx: &App) -> Option<Self> {
        let services = AppServices::global(cx);
        let profile = services.active_profile();
        if !profile.ai.enabled || chatgpt_settings::busy(&profile.id, cx) {
            return None;
        }
        Some(Self {
            registration: profile.ai.active_chatgpt_registration.clone()?,
            model: profile.ai.chatgpt_model.clone()?,
            revision: services
                .ai_requests
                .revisions
                .get(&profile.id)
                .copied()
                .unwrap_or_default(),
        })
    }
}

#[derive(Default)]
pub(crate) struct Requests {
    jobs: HashMap<PathBuf, (String, Arc<AtomicBool>)>,
    revisions: HashMap<String, u64>,
    paused: HashSet<String>,
}

pub(crate) fn invalidate(profile: &str, cx: &mut App) {
    let requests = &mut cx.global_mut::<AppServices>().ai_requests;
    *requests.revisions.entry(profile.to_owned()).or_default() += 1;
    for (owner, cancelled) in requests.jobs.values() {
        if owner == profile {
            cancelled.store(true, Ordering::Release);
        }
    }
}

/// A failed draft: the provider's error, or a reply the caller's parser refused.
pub(crate) enum Failure<E> {
    Provider(AiError),
    Draft { error: E, reply: Arc<str> },
}

impl Failure<AiError> {
    pub(crate) fn into_error(self) -> AiError {
        match self {
            Self::Provider(error) | Self::Draft { error, .. } => error,
        }
    }
}

/// Which way a refused reply missed the draft format, without its text.
fn draft_check(reply: &str) -> &'static str {
    if reply.trim_start().starts_with("```") {
        "fenced"
    } else if serde_json::from_str::<serde::de::IgnoredAny>(reply).is_err() {
        "not_json"
    } else {
        "schema"
    }
}

/// An invalid-draft error that describes `reply` without holding it.
fn invalid_draft(reply: &str) -> AiError {
    let mut error: AiError = ErrorCategory::InvalidDraft.into();
    error.diagnostics.check = Some(draft_check(reply));
    error.diagnostics.bytes = reply.len() as u64;
    error
}

/// Sends `evidence` and parses the reply off the main thread. Usage data
/// records the kind, outcome, duration and model, and for a failure the
/// error category and the reply's shape, never its text.
#[allow(clippy::too_many_arguments)]
pub(crate) fn generate<T: Send + 'static, E: Send + 'static>(
    workdir: &Path,
    profile: &str,
    provider: &Provider,
    task: DraftKind,
    evidence: SharedString,
    cancelled: Arc<AtomicBool>,
    parse: impl FnOnce(&str) -> Result<T, E> + Send + 'static,
    cx: &mut App,
) -> Result<Task<Result<T, Failure<E>>>, &'static str> {
    if Provider::active(cx).as_ref() != Some(provider)
        || AppServices::global(cx).active_profile().id != profile
    {
        return Err("The active ChatGPT connection changed. Start a new draft.");
    }
    let requests = &mut cx.global_mut::<AppServices>().ai_requests;
    if requests.jobs.contains_key(workdir) {
        return Err(
            "The previous request for this repository is still stopping. Try again shortly.",
        );
    }
    // All callers arrive from an explicit Generate or Try Again action.
    requests.paused.remove(&provider.registration);
    requests.jobs.insert(
        workdir.to_path_buf(),
        (profile.to_owned(), cancelled.clone()),
    );
    let started = Instant::now();
    let client = AppServices::global(cx).chatgpt_client.clone();
    let sessions = chatgpt_settings::sessions(cx);
    let registration = provider.registration.clone();
    let model = provider.model.clone();
    let worker = cx.background_spawn({
        let profile = profile.to_owned();
        let registration = registration.clone();
        let model = model.clone();
        let cancelled = cancelled.clone();
        async move {
            let request = || -> Result<String, AiError> {
                let account = sessions
                    .lock(&profile, &registration, &cancelled)?
                    .current(&cancelled)?;
                let connection = client.chatgpt_connection(&account, model)?;
                ryft_ai::generate(&connection, task, &evidence, &cancelled)
            };
            let text = request().map_err(Failure::Provider)?;
            parse(&text).map_err(|error| Failure::Draft {
                error,
                reply: text.into(),
            })
        }
    });
    let workdir = workdir.to_path_buf();
    Ok(cx.spawn(async move |cx| {
        let result = worker.await;
        cx.update(|cx| {
            let requests = &mut cx.global_mut::<AppServices>().ai_requests;
            requests.jobs.remove(&workdir);
            if matches!(&result, Err(Failure::Provider(error)) if error.category == ErrorCategory::Limit)
            {
                requests.paused.insert(registration);
            }
            let mut event = AiDraftFinished::new(
                telemetry_kind(task),
                Outcome::Succeeded,
                None,
                telemetry::duration_ms(started.elapsed()),
                ModelName::new(&model),
            );
            let failure = match &result {
                _ if cancelled.load(Ordering::Acquire) => {
                    event.outcome = Outcome::Cancelled;
                    None
                }
                Ok(_) => None,
                Err(Failure::Provider(error)) if error.category == ErrorCategory::Cancelled => {
                    event.outcome = Outcome::Cancelled;
                    None
                }
                Err(Failure::Provider(error)) => Some(Cow::Borrowed(error)),
                Err(Failure::Draft { reply, .. }) => Some(Cow::Owned(invalid_draft(reply))),
            };
            if let Some(error) = failure {
                let diagnostics = &error.diagnostics;
                event.outcome = Outcome::Failed;
                event.error_kind = Some(Name::new(error.category.telemetry_kind()));
                event.check = diagnostics.check.map(Name::new);
                event.content_type = diagnostics.content_type.map(Name::new);
                event.event_types = diagnostics
                    .event_types
                    .iter()
                    .filter_map(|token| Name::from_token(token))
                    .collect();
                event.events = (diagnostics.events > 0).then_some(diagnostics.events);
                event.bytes = Some(diagnostics.bytes).filter(|bytes| *bytes > 0);
                event.provider_code = diagnostics
                    .provider_code
                    .as_deref()
                    .and_then(Name::from_token);
                event.incomplete_reason = diagnostics
                    .incomplete_reason
                    .as_deref()
                    .and_then(Name::from_token);
            }
            telemetry::record(cx, Event::AiDraftFinished(Box::new(event)));
        });
        result
    }))
}

/// Records whether a finished draft was used or discarded.
pub(crate) fn draft_resolved(task: DraftKind, used: bool, cx: &mut App) {
    telemetry::record(
        cx,
        Event::AiDraftResolved {
            kind: telemetry_kind(task),
            used,
        },
    );
}

fn telemetry_kind(task: DraftKind) -> AiDraftKind {
    match task {
        DraftKind::CommitMessage => AiDraftKind::CommitMessage,
        DraftKind::PullRequest => AiDraftKind::PullRequest,
        #[cfg(feature = "compose-commits-preview")]
        DraftKind::CommitPlan => AiDraftKind::CommitPlan,
    }
}

pub(crate) fn plan_paused(provider: &Provider, cx: &App) -> bool {
    AppServices::global(cx)
        .ai_requests
        .paused
        .contains(&provider.registration)
}
