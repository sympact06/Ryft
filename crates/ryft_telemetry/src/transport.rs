//! Turns the queue into batches and sends them to the website.

use std::{fs, io, path::Path, time::Duration};

use chrono::{DateTime, NaiveDate, Utc};
use serde::Serialize;
use ureq::Agent;

use crate::{Context, Event, Queue, Timestamp};

pub const SCHEMA: u32 = 1;
pub const MAX_BATCH_EVENTS: usize = 500;
pub const MAX_BATCH_BYTES: usize = 512 * 1024;
pub const SENT_DIRECTORY: &str = "sent";
/// How long "Show Sent Data" keeps a day's batches.
pub const SENT_RETENTION_DAYS: i64 = 7;
/// Room left for the envelope around the events.
const ENVELOPE_BYTES: usize = 512;

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Batch {
    pub schema: u32,
    pub batch_id: String,
    pub install_id: String,
    pub sent_at: Timestamp,
    pub sessions: Vec<SessionBatch>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SessionBatch {
    pub session_id: String,
    pub context: Context,
    pub events: Vec<WireEvent>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct WireEvent {
    pub seq: u64,
    pub at: Timestamp,
    #[serde(flatten)]
    pub event: Event,
}

impl Batch {
    pub fn event_count(&self) -> usize {
        self.sessions
            .iter()
            .map(|session| session.events.len())
            .sum()
    }

    pub fn to_json(&self) -> serde_json::Result<String> {
        serde_json::to_string(self)
    }
}

/// Groups the queue into batches of at most 500 events and 512 KB, by
/// session. Events already given a batch id go out in that batch again;
/// the rest get new batches, and their ids are stored in the queue.
pub fn build_batches(queue: &mut Queue, install_id: &str, now: DateTime<Utc>) -> Vec<Batch> {
    let mut batches: Vec<Batch> = Vec::new();
    let mut open: Option<(Batch, usize)> = None;
    // Earlier batches first, in queue order, so a retried batch stays whole.
    let mut assigned: Vec<String> = Vec::new();
    for event in queue.events() {
        if let Some(batch_id) = &event.batch_id
            && !assigned.contains(batch_id)
        {
            assigned.push(batch_id.clone());
        }
    }
    for batch_id in &assigned {
        let mut batch = empty_batch(batch_id.clone(), install_id, now);
        for event in queue.events() {
            if event.batch_id.as_deref() == Some(batch_id.as_str()) {
                add_event(&mut batch, event);
            }
        }
        batches.push(batch);
    }
    for event in queue.events_mut() {
        if event.batch_id.is_some() {
            continue;
        }
        let size = serde_json::to_string(&WireEvent {
            seq: event.seq,
            at: event.at,
            event: event.event.clone(),
        })
        .map_or(0, |text| text.len() + 1);
        let context_size = serde_json::to_string(&event.context).map_or(0, |text| text.len());
        let session_size = context_size + event.session_id.len() + 64;
        let full = open.as_ref().is_some_and(|(batch, bytes)| {
            let new_session = !batch
                .sessions
                .iter()
                .any(|session| session.session_id == event.session_id);
            batch.event_count() >= MAX_BATCH_EVENTS
                || bytes + size + if new_session { session_size } else { 0 } > MAX_BATCH_BYTES
        });
        if full && let Some((batch, _)) = open.take() {
            batches.push(batch);
        }
        let (batch, bytes) = open.get_or_insert_with(|| {
            (
                empty_batch(uuid::Uuid::new_v4().to_string(), install_id, now),
                ENVELOPE_BYTES,
            )
        });
        if !batch
            .sessions
            .iter()
            .any(|session| session.session_id == event.session_id)
        {
            *bytes += session_size;
        }
        *bytes += size;
        event.batch_id = Some(batch.batch_id.clone());
        add_event(batch, event);
    }
    if let Some((batch, _)) = open {
        batches.push(batch);
    }
    batches
}

fn empty_batch(batch_id: String, install_id: &str, now: DateTime<Utc>) -> Batch {
    Batch {
        schema: SCHEMA,
        batch_id,
        install_id: install_id.to_string(),
        sent_at: Timestamp(now),
        sessions: Vec::new(),
    }
}

/// A session's context is its newest one, which knows git's version once
/// git was found.
fn add_event(batch: &mut Batch, event: &crate::QueuedEvent) {
    let wire = WireEvent {
        seq: event.seq,
        at: event.at,
        event: event.event.clone(),
    };
    match batch
        .sessions
        .iter_mut()
        .find(|session| session.session_id == event.session_id)
    {
        Some(session) => {
            session.context = event.context.clone();
            session.events.push(wire);
        }
        None => batch.sessions.push(SessionBatch {
            session_id: event.session_id.clone(),
            context: event.context.clone(),
            events: vec![wire],
        }),
    }
}

/// What to do with a batch after sending it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Accepted: drop it from the queue.
    Sent,
    /// Refused as invalid (413 or 422): drop it, sending it again can't help.
    Rejected,
    /// Rate limited, a server error or no connection: keep it and wait.
    Retry,
}

impl Outcome {
    pub fn from_status(status: u16) -> Outcome {
        match status {
            200..=299 => Outcome::Sent,
            413 | 422 => Outcome::Rejected,
            _ => Outcome::Retry,
        }
    }
}

fn agent() -> Agent {
    Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(30)))
        .user_agent(concat!("Ryft/", env!("CARGO_PKG_VERSION")))
        .build()
        .new_agent()
}

/// Posts `body`, the JSON of one batch. Blocks; run it off the main thread.
/// The request carries no cookies and no credentials.
pub fn send(endpoint: &str, body: &str) -> Outcome {
    match agent()
        .post(endpoint)
        .content_type("application/json")
        .send(body)
    {
        Ok(response) => {
            let status = response.status().as_u16();
            if status >= 300 {
                tracing::debug!("telemetry batch answered {status}");
            }
            Outcome::from_status(status)
        }
        Err(error) => {
            tracing::debug!("couldn't send telemetry: {error}");
            Outcome::Retry
        }
    }
}

/// Appends a sent batch to `sent/<date>.jsonl` and removes days past the
/// retention.
pub fn record_sent(directory: &Path, body: &str, now: DateTime<Utc>) -> io::Result<()> {
    let sent = directory.join(SENT_DIRECTORY);
    fs::create_dir_all(&sent)?;
    let today = now.date_naive();
    let path = sent.join(format!("{}.jsonl", today.format("%Y-%m-%d")));
    let mut text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error),
    };
    text.push_str(body);
    text.push('\n');
    crate::write_atomically(&path, text.as_bytes())?;
    for entry in fs::read_dir(&sent)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(date) = name
            .to_str()
            .and_then(|name| name.strip_suffix(".jsonl"))
            .and_then(|date| NaiveDate::parse_from_str(date, "%Y-%m-%d").ok())
        else {
            continue;
        };
        if (today - date).num_days() >= SENT_RETENTION_DAYS {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicU16, Ordering},
    };

    use ryft_github::test_support::{MockServer, reply};

    use super::*;
    use crate::queue::tests::queued;

    #[test]
    fn batches_split_at_500_events_and_group_by_session() {
        let directory = tempfile::tempdir().unwrap();
        let mut queue = Queue::load(directory.path());
        let now = Utc::now();
        for seq in 0..450 {
            queue.push(queued("first", seq, now));
        }
        for seq in 0..100 {
            queue.push(queued("second", seq, now));
        }
        let batches = build_batches(&mut queue, "install", now);
        assert_eq!(batches.len(), 2);
        assert_eq!(batches[0].event_count(), 500);
        assert_eq!(batches[1].event_count(), 50);
        let sessions: Vec<(&str, usize)> = batches[0]
            .sessions
            .iter()
            .map(|session| (session.session_id.as_str(), session.events.len()))
            .collect();
        assert_eq!(sessions, [("first", 450), ("second", 50)]);
        assert!(
            batches
                .iter()
                .all(|batch| batch.to_json().unwrap().len() <= MAX_BATCH_BYTES)
        );
        // Building again reuses the ids, so a retry is recognized as a repeat.
        let again = build_batches(&mut queue, "install", now);
        let ids = |batches: &[Batch]| -> Vec<String> {
            batches.iter().map(|batch| batch.batch_id.clone()).collect()
        };
        assert_eq!(ids(&again), ids(&batches));
        assert_eq!(again[0].event_count(), 500);
    }

    #[test]
    fn send_follows_the_answer() {
        let status = Arc::new(AtomicU16::new(202));
        let answer = status.clone();
        let server = MockServer::start(move |_, _| {
            reply(
                answer.load(Ordering::SeqCst),
                "{\"accepted\":1,\"rejected\":0}",
            )
        })
        .unwrap();
        let endpoint = format!("{}/api/telemetry", server.base());
        let directory = tempfile::tempdir().unwrap();
        let now = Utc::now();
        let mut queue = Queue::load(directory.path());

        for (code, expected, remaining) in [
            (503, Outcome::Retry, 1),
            (429, Outcome::Retry, 1),
            (422, Outcome::Rejected, 0),
        ] {
            queue.clear();
            queue.push(queued("session", 1, now));
            status.store(code, Ordering::SeqCst);
            let batch = build_batches(&mut queue, "install", now).remove(0);
            let outcome = send(&endpoint, &batch.to_json().unwrap());
            assert_eq!(outcome, expected, "{code}");
            if outcome != Outcome::Retry {
                queue.remove_batch(&batch.batch_id);
            }
            assert_eq!(queue.len(), remaining, "{code}");
        }

        queue.clear();
        queue.push(queued("session", 1, now));
        status.store(202, Ordering::SeqCst);
        let batch = build_batches(&mut queue, "install", now).remove(0);
        assert_eq!(send(&endpoint, &batch.to_json().unwrap()), Outcome::Sent);
        queue.remove_batch(&batch.batch_id);
        assert!(queue.is_empty());

        let request = server.requests().pop().unwrap();
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/api/telemetry");
        assert_eq!(
            request.headers.get("user-agent").map(String::as_str),
            Some(concat!("Ryft/", env!("CARGO_PKG_VERSION")))
        );
        assert!(!request.headers.contains_key("cookie"));
        assert!(!request.headers.contains_key("authorization"));
        let body: serde_json::Value = serde_json::from_str(&request.body).unwrap();
        assert_eq!(body["batch_id"], batch.batch_id.as_str());
    }

    #[test]
    fn unreachable_servers_keep_the_batch() {
        assert_eq!(
            send("http://127.0.0.1:9/api/telemetry", "{}"),
            Outcome::Retry
        );
    }

    #[test]
    fn sent_batches_are_kept_for_a_week() {
        let directory = tempfile::tempdir().unwrap();
        let now = Utc::now();
        record_sent(
            directory.path(),
            "{\"old\":1}",
            now - chrono::Duration::days(8),
        )
        .unwrap();
        record_sent(directory.path(), "{\"new\":1}", now).unwrap();
        record_sent(directory.path(), "{\"new\":2}", now).unwrap();
        let files: Vec<_> = fs::read_dir(directory.path().join(SENT_DIRECTORY))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(files.len(), 1);
        assert_eq!(
            fs::read_to_string(&files[0]).unwrap(),
            "{\"new\":1}\n{\"new\":2}\n"
        );
    }
}
