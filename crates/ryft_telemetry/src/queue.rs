//! Events waiting to be sent, kept in `<config>/telemetry/queue.jsonl` so a
//! quit or an offline day loses nothing.

use std::{
    collections::VecDeque,
    fs, io,
    path::{Path, PathBuf},
};

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

use crate::{Context, Event, Timestamp, write_atomically};

pub const QUEUE_FILE: &str = "queue.jsonl";
/// The oldest events are dropped beyond this many.
pub const MAX_QUEUED_EVENTS: usize = 5000;
/// Events older than this are dropped unsent.
pub const MAX_QUEUED_AGE_DAYS: i64 = 30;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct QueuedEvent {
    pub session_id: String,
    pub context: Context,
    pub seq: u64,
    pub at: Timestamp,
    pub event: Event,
    /// Set once the event went into a batch, so a batch that has to be
    /// retried keeps its id and the website can recognize a repeat.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_id: Option<String>,
}

#[derive(Debug)]
pub struct Queue {
    path: PathBuf,
    events: VecDeque<QueuedEvent>,
}

impl Queue {
    /// Reads the queue in `directory`, skipping lines that no longer parse
    /// (an older catalog, or a cut-off write).
    pub fn load(directory: &Path) -> Queue {
        let path = directory.join(QUEUE_FILE);
        let events = match fs::read_to_string(&path) {
            Ok(text) => text
                .lines()
                .filter(|line| !line.trim().is_empty())
                .filter_map(|line| {
                    serde_json::from_str(line)
                        .map_err(|error| tracing::debug!("dropping a queued event: {error}"))
                        .ok()
                })
                .collect(),
            Err(error) => {
                if error.kind() != io::ErrorKind::NotFound {
                    tracing::warn!("couldn't read {}: {error}", path.display());
                }
                VecDeque::new()
            }
        };
        let mut queue = Queue { path, events };
        queue.prune(Utc::now());
        queue
    }

    pub fn push(&mut self, event: QueuedEvent) {
        self.events.push_back(event);
        while self.events.len() > MAX_QUEUED_EVENTS {
            self.events.pop_front();
        }
    }

    /// Drops events past the age limit.
    pub fn prune(&mut self, now: DateTime<Utc>) {
        let cutoff = now - Duration::days(MAX_QUEUED_AGE_DAYS);
        self.events.retain(|event| event.at.0 >= cutoff);
        while self.events.len() > MAX_QUEUED_EVENTS {
            self.events.pop_front();
        }
    }

    pub fn events(&self) -> impl Iterator<Item = &QueuedEvent> {
        self.events.iter()
    }

    pub(crate) fn events_mut(&mut self) -> impl Iterator<Item = &mut QueuedEvent> {
        self.events.iter_mut()
    }

    pub fn len(&self) -> usize {
        self.events.len()
    }

    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    /// Removes the events of a batch that was sent or refused.
    pub fn remove_batch(&mut self, batch_id: &str) {
        self.events
            .retain(|event| event.batch_id.as_deref() != Some(batch_id));
    }

    pub fn clear(&mut self) {
        self.events.clear();
    }

    pub fn to_jsonl(&self) -> String {
        let mut text = String::new();
        for event in &self.events {
            match serde_json::to_string(event) {
                Ok(line) => {
                    text.push_str(&line);
                    text.push('\n');
                }
                Err(error) => tracing::warn!("couldn't save a queued event: {error}"),
            }
        }
        text
    }

    /// Writes the queue atomically, removing the file when it's empty.
    pub fn save(&self) -> io::Result<()> {
        if self.events.is_empty() {
            return match fs::remove_file(&self.path) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
                _ => Ok(()),
            };
        }
        write_atomically(&self.path, self.to_jsonl().as_bytes())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{
        InstallKind,
        event::{Semver, Thread},
        panic::sanitize_location,
    };

    pub(crate) fn context() -> Context {
        Context {
            app_version: Semver::new(0, 1, 7),
            os: crate::Os::Macos,
            os_version: crate::MajorMinor::parse("26.1"),
            arch: crate::Arch::Aarch64,
            install_kind: InstallKind::MacBundle,
            locale: crate::Locale::parse("nl-NL"),
            git_version: crate::MajorMinor::parse("2.47"),
        }
    }

    pub(crate) fn queued(session: &str, seq: u64, at: DateTime<Utc>) -> QueuedEvent {
        QueuedEvent {
            session_id: session.to_string(),
            context: context(),
            seq,
            at: Timestamp(chrono::SubsecRound::trunc_subsecs(at, 3)),
            event: Event::Heartbeat { foreground_s: 600 },
            batch_id: None,
        }
    }

    #[test]
    fn the_queue_keeps_the_newest_events() {
        let directory = tempfile::tempdir().unwrap();
        let mut queue = Queue::load(directory.path());
        let now = Utc::now();
        for seq in 0..(MAX_QUEUED_EVENTS as u64 + 10) {
            queue.push(queued("a", seq, now));
        }
        assert_eq!(queue.len(), MAX_QUEUED_EVENTS);
        assert_eq!(queue.events().next().unwrap().seq, 10);
    }

    #[test]
    fn old_events_are_dropped() {
        let directory = tempfile::tempdir().unwrap();
        let mut queue = Queue::load(directory.path());
        let now = Utc::now();
        queue.push(queued("a", 1, now - Duration::days(31)));
        queue.push(queued("a", 2, now - Duration::days(29)));
        queue.prune(now);
        let seqs: Vec<u64> = queue.events().map(|event| event.seq).collect();
        assert_eq!(seqs, [2]);
    }

    #[test]
    fn the_queue_survives_a_restart() {
        let directory = tempfile::tempdir().unwrap();
        let mut queue = Queue::load(directory.path());
        let now = Utc::now();
        queue.push(queued("a", 1, now));
        queue.push(QueuedEvent {
            event: Event::Panic {
                location: sanitize_location("crates/ryft/src/ryft.rs", 3),
                thread: Thread::Main,
            },
            ..queued("a", 2, now)
        });
        queue.save().unwrap();
        // A line from a newer or older catalog is skipped, not fatal.
        let path = directory.path().join(QUEUE_FILE);
        let mut text = fs::read_to_string(&path).unwrap();
        text.push_str("{\"not\":\"an event\"}\n");
        fs::write(&path, text).unwrap();
        let reloaded = Queue::load(directory.path());
        let events: Vec<&QueuedEvent> = reloaded.events().collect();
        let original: Vec<&QueuedEvent> = queue.events().collect();
        assert_eq!(events, original);
        queue.clear();
        queue.save().unwrap();
        assert!(!path.exists());
    }
}
