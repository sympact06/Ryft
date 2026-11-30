use std::{
    io::Read,
    sync::atomic::{AtomicBool, Ordering},
};

use serde::Deserialize;
use serde_json::{Value, json};
use ureq::http::Response;

use super::Account;
use crate::{
    AiError, Body, Client, Connection, DraftKind, ErrorCategory, MAX_EVENT_TYPES, MAX_JSON,
    MAX_REPORTED_REPLY, MAX_TEXT, Model, RawReply, check_cancelled, http_error, read_failure,
    read_json, read_json_with_limit, snake_token,
};

// The account catalog includes metadata such as model instructions that Ryft ignores.
const MAX_CATALOG_BYTES: u64 = 16 * 1024 * 1024;

pub fn models(
    client: &Client,
    account: &Account,
    cancelled: &AtomicBool,
) -> Result<Vec<Model>, AiError> {
    check_cancelled(cancelled)?;
    let token = account.access_token()?;
    let response = client
        .agent
        .get(client.api_url("/v1/models"))
        .header("authorization", format!("Bearer {token}"))
        .call();
    check_cancelled(cancelled)?;
    let mut response = response.map_err(http_error)?;
    check_response(&mut response, cancelled)?;
    let catalog: Catalog = read_json_with_limit(response.body_mut(), cancelled, MAX_CATALOG_BYTES)?;
    Ok(catalog
        .models
        .into_iter()
        .filter_map(|model| {
            (model.visibility == "list"
                && valid_model_name(&model.slug)
                && valid_model_name(&model.display_name))
            .then_some(Model {
                id: model.slug,
                display_name: model.display_name,
            })
        })
        .collect())
}

#[derive(Deserialize)]
struct Catalog {
    models: Vec<CatalogModel>,
}

#[derive(Deserialize)]
struct CatalogModel {
    visibility: String,
    slug: String,
    display_name: String,
}

fn valid_model_name(name: &str) -> bool {
    !name.trim().is_empty() && name.len() <= 256 && !name.chars().any(char::is_control)
}

pub(crate) fn generate(
    connection: &Connection,
    task: DraftKind,
    evidence: &str,
    cancelled: &AtomicBool,
) -> Result<String, AiError> {
    check_cancelled(cancelled)?;
    let response = connection
        .client
        .agent
        .post(connection.client.api_url("/v1/responses"))
        .header(
            "authorization",
            format!("Bearer {}", connection.access_token),
        )
        .header("accept", "text/event-stream")
        .config()
        .timeout_global(Some(task.timeout()))
        .build()
        .send_json(json!({
            "model": connection.model,
            "input": [{"role": "user", "content": evidence}],
            "instructions": task.instructions(),
            "store": false,
            "stream": true,
        }));
    check_cancelled(cancelled)?;
    let mut response = response.map_err(http_error)?;
    let status = response.status().as_u16();
    let request_id = request_id(&response);
    let mime = response
        .body()
        .mime_type()
        .map(|mime| mime.trim().to_owned());
    let content_type = match mime.as_deref() {
        None | Some("") => "none",
        Some(mime) if mime.eq_ignore_ascii_case("text/event-stream") => "sse",
        Some(mime) if mime.eq_ignore_ascii_case("application/json") => "json",
        Some(_) => "other",
    };
    let mut reader = Capture {
        inner: response.body_mut().as_reader(),
        kept: Vec::new(),
        bytes: 0,
    };
    let result = if status != 200 {
        let body = drain(&mut reader, cancelled);
        check_cancelled(cancelled)?;
        let code = serde_json::from_slice::<HttpError>(&body)
            .ok()
            .and_then(|body| body.error.code);
        Err(provider_error(code.as_deref(), Some(status), None))
    } else if content_type == "none" || content_type == "sse" {
        // The ChatGPT plan route streams without a content type.
        stream(&mut reader, cancelled)
    } else {
        drain(&mut reader, cancelled);
        Err(invalid_response(
            "content_type",
            format!("content type {}", token(mime.as_deref().unwrap_or(""))),
        ))
    };
    result.map_err(|mut error| {
        error.status = Some(status);
        error.request_id = request_id;
        error.diagnostics.content_type = Some(content_type);
        error.diagnostics.bytes = reader.bytes;
        error.reply = Some(RawReply::new(&reader.kept));
        error
    })
}

/// Counts a reply's bytes and keeps its start for an error report.
struct Capture<R> {
    inner: R,
    kept: Vec<u8>,
    bytes: u64,
}

impl<R: Read> Read for Capture<R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let count = self.inner.read(buffer)?;
        self.bytes += count as u64;
        let room = MAX_REPORTED_REPLY.saturating_sub(self.kept.len());
        self.kept.extend_from_slice(&buffer[..count.min(room)]);
        Ok(count)
    }
}

/// Reads at most a little more than `MAX_JSON` of an error reply.
fn drain(reader: &mut impl Read, cancelled: &AtomicBool) -> Vec<u8> {
    let mut body = Vec::new();
    let mut buffer = [0u8; 8192];
    while body.len() <= MAX_JSON && !cancelled.load(Ordering::Acquire) {
        match reader.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(count) => body.extend_from_slice(&buffer[..count]),
        }
    }
    body
}

#[derive(Default)]
struct Output {
    /// The message item whose text deltas are streaming.
    item_id: Option<String>,
    deltas: String,
    /// The complete text of the last finished message item.
    done: Option<String>,
    event_types: Vec<String>,
    events: u32,
}

impl Output {
    fn event(&mut self, data: &[u8]) -> Result<Option<String>, AiError> {
        self.events = self.events.saturating_add(1);
        // Only the events below are read; others may change shape freely.
        let Ok(event) = serde_json::from_slice::<Value>(data) else {
            return Ok(None);
        };
        let kind = event["type"].as_str().unwrap_or_default();
        if let Some(token) = snake_token(kind)
            && self.event_types.len() < MAX_EVENT_TYPES
            && !self.event_types.contains(&token)
        {
            self.event_types.push(token);
        }
        let unreadable = || {
            invalid_response(
                "unreadable_event",
                format!("unreadable {} event", token(kind)),
            )
        };
        match kind {
            "response.output_text.delta" => {
                let delta = event["delta"].as_str().ok_or_else(unreadable)?;
                let item = event["item_id"].as_str();
                if item != self.item_id.as_deref() {
                    self.item_id = item.map(str::to_owned);
                    self.deltas.clear();
                    self.done = None;
                }
                push_text(&mut self.deltas, delta)?;
            }
            "response.output_item.done" if event["item"]["type"] == "message" => {
                let mut text = String::new();
                for part in event["item"]["content"].as_array().into_iter().flatten() {
                    match (part["type"].as_str(), part["text"].as_str()) {
                        (Some("output_text"), Some(part)) => push_text(&mut text, part)?,
                        (Some("refusal"), _) => return Err(ErrorCategory::Incomplete.into()),
                        _ => {}
                    }
                }
                if !text.is_empty() {
                    self.done = Some(text);
                }
            }
            "response.completed" => {
                let response = event
                    .get("response")
                    .filter(|response| response.is_object())
                    .ok_or_else(unreadable)?;
                // Some responses omit the redundant status field.
                if let Some(status) = response["status"].as_str()
                    && status != "completed"
                {
                    return Err(invalid_response(
                        "response_status",
                        format!("response status {}", token(status)),
                    ));
                }
                // A finished message item has its complete text; deltas only
                // stream it. A preamble message is replaced by the final one.
                let text = self
                    .done
                    .take()
                    .unwrap_or_else(|| std::mem::take(&mut self.deltas));
                if text.trim().is_empty() {
                    return Err(invalid_response(
                        "no_output_text",
                        "completed without output text".into(),
                    ));
                }
                return Ok(Some(text));
            }
            "response.failed" | "error" => {
                let code = event["code"]
                    .as_str()
                    .or_else(|| event["response"]["error"]["code"].as_str());
                return Err(provider_error(code, None, None));
            }
            "response.incomplete" => {
                let mut error: AiError = ErrorCategory::Incomplete.into();
                error.diagnostics.incomplete_reason =
                    event["response"]["incomplete_details"]["reason"]
                        .as_str()
                        .and_then(snake_token);
                return Err(error);
            }
            "response.refusal.delta" | "response.refusal.done" => {
                return Err(ErrorCategory::Incomplete.into());
            }
            _ => {}
        }
        Ok(None)
    }
}

fn push_text(text: &mut String, part: &str) -> Result<(), AiError> {
    if text.len() + part.len() > MAX_TEXT {
        return Err(ErrorCategory::TooLarge.into());
    }
    text.push_str(part);
    Ok(())
}

fn invalid_response(check: &'static str, detail: String) -> AiError {
    let mut error: AiError = ErrorCategory::InvalidResponse.into();
    error.detail = Some(detail);
    error.diagnostics.check = Some(check);
    error
}

// Diagnostic tokens only: event types, statuses and MIME types, never content.
fn token(value: &str) -> String {
    let token: String = value
        .chars()
        .take(64)
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/' | '+'))
        .collect();
    if token.is_empty() {
        "none".into()
    } else {
        token
    }
}

#[derive(Deserialize)]
struct ProviderError {
    code: Option<String>,
}

#[derive(Deserialize)]
struct HttpError {
    error: ProviderError,
}

fn stream(reader: impl Read, cancelled: &AtomicBool) -> Result<String, AiError> {
    let mut output = Output::default();
    read_stream(reader, cancelled, &mut output).map_err(|mut error| {
        error.diagnostics.event_types = std::mem::take(&mut output.event_types);
        error.diagnostics.events = output.events;
        error
    })
}

fn read_stream(
    mut reader: impl Read,
    cancelled: &AtomicBool,
    output: &mut Output,
) -> Result<String, AiError> {
    let mut line = Vec::new();
    let mut data = Vec::new();
    let mut cr = false;
    let mut buffer = [0u8; 8192];
    loop {
        check_cancelled(cancelled)?;
        let count = reader.read(&mut buffer);
        check_cancelled(cancelled)?;
        let count = count.map_err(|error| read_failure(&error))?;
        if count == 0 {
            let mut error: AiError = ErrorCategory::Incomplete.into();
            error.detail = Some("stream ended before completion".into());
            error.diagnostics.check = Some("stream_ended");
            return Err(error);
        }
        for &byte in &buffer[..count] {
            if std::mem::take(&mut cr) && byte == b'\n' {
                continue;
            }
            if !matches!(byte, b'\n' | b'\r') {
                if line.len() == MAX_JSON {
                    return Err(ErrorCategory::TooLarge.into());
                }
                line.push(byte);
                continue;
            }
            cr = byte == b'\r';
            if line.is_empty() {
                check_cancelled(cancelled)?;
                if !data.is_empty() {
                    data.pop();
                    let result = output.event(&data);
                    data.clear();
                    if let Some(text) = result? {
                        return Ok(text);
                    }
                }
            } else if let Some(value) = line.strip_prefix(b"data:") {
                let value = value.strip_prefix(b" ").unwrap_or(value);
                if data.len() + value.len() + 1 > MAX_JSON {
                    return Err(ErrorCategory::TooLarge.into());
                }
                data.extend_from_slice(value);
                data.push(b'\n');
            }
            line.clear();
        }
    }
}

fn check_response(response: &mut Response<Body>, cancelled: &AtomicBool) -> Result<(), AiError> {
    let status = response.status().as_u16();
    if status == 200 {
        return Ok(());
    }
    let request_id = request_id(response);
    let body = read_json::<HttpError>(response.body_mut(), cancelled).ok();
    check_cancelled(cancelled)?;
    Err(provider_error(
        body.as_ref().and_then(|body| body.error.code.as_deref()),
        Some(status),
        request_id,
    ))
}

fn request_id(response: &Response<Body>) -> Option<String> {
    let id = response.headers().get("x-request-id")?.to_str().ok()?;
    (id.len() <= 128
        && id.starts_with("req_")
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-'))
    .then(|| id.to_owned())
}

fn provider_error(code: Option<&str>, status: Option<u16>, request_id: Option<String>) -> AiError {
    use ErrorCategory as Category;
    let known = [
        ("subscription_sharing_usage_limit_exceeded", Category::Limit),
        (
            "subscription_sharing_usage_unavailable",
            Category::Unavailable,
        ),
        (
            "subscription_sharing_user_unavailable",
            Category::Unavailable,
        ),
        (
            "subscription_sharing_user_not_eligible",
            Category::Permission,
        ),
        (
            "subscription_sharing_unsupported_capability",
            Category::Rejected,
        ),
        (
            "subscription_sharing_route_not_supported",
            Category::Permission,
        ),
        (
            "subscription_sharing_invalid_user",
            Category::Authentication,
        ),
        ("chatpass_v2_scope_not_authorized", Category::Permission),
        (
            "chatpass_v2_invalid_authorization_context",
            Category::Permission,
        ),
    ]
    .into_iter()
    .find(|(name, _)| Some(*name) == code);
    let (provider_code, category) = known.map_or_else(
        || {
            (
                None,
                match status {
                    Some(401) => Category::Authentication,
                    Some(403) => Category::Permission,
                    Some(429) => Category::Limit,
                    Some(500..=599) => Category::Unavailable,
                    _ => Category::Rejected,
                },
            )
        },
        |(name, category)| (Some(name), category),
    );
    let mut error: AiError = category.into();
    error.status = status;
    error.provider_code = provider_code;
    error.request_id = request_id;
    error.diagnostics.provider_code = code.and_then(snake_token);
    error
}

#[cfg(test)]
mod tests;
