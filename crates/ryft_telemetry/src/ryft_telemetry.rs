//! Anonymous usage telemetry: the event catalog, the on-disk queue and the
//! transport to the Ryft website. No UI; the app's `telemetry` module
//! decides when to record and send.

pub mod context;
pub mod counters;
pub mod event;
pub mod panic;
pub mod queue;
pub mod transport;

use std::{fmt, fs, io, path::Path};

use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

pub use context::{Arch, Context, InstallKind, Locale, MajorMinor, Os};
pub use event::{Event, Name, Semver};
pub use queue::{Queue, QueuedEvent};
pub use transport::{Batch, Outcome};

/// The website's telemetry endpoint; `RYFT_TELEMETRY_URL` overrides it.
pub const DEFAULT_ENDPOINT: &str = "https://ryft.accesshlabs.com/api/telemetry";
/// The page explaining what Ryft collects.
pub const INFO_URL: &str = "https://ryft.accesshlabs.com/telemetry";

/// A UTC time with millisecond precision, as `2026-11-28T20:58:12.123Z`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Timestamp(pub DateTime<Utc>);

impl Timestamp {
    pub fn now() -> Timestamp {
        Timestamp(Utc::now())
    }

    pub fn parse(text: &str) -> Option<Timestamp> {
        DateTime::parse_from_rfc3339(text)
            .ok()
            .map(|time| Timestamp(time.with_timezone(&Utc)))
    }
}

impl fmt::Display for Timestamp {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0.to_rfc3339_opts(SecondsFormat::Millis, true))
    }
}

impl Serialize for Timestamp {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Timestamp {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Timestamp::parse(&text).ok_or_else(|| de::Error::custom("not an RFC 3339 time"))
    }
}

/// Writes a temporary file next to `path` and renames it over `path`, so a
/// crash never leaves half a file.
pub fn write_atomically(path: &Path, contents: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(".tmp");
    fs::write(&temporary, contents)?;
    fs::rename(&temporary, path)
}

/// A batch holding one sample of every event, the fixture the website's
/// tests accept.
pub fn sample_batch() -> Batch {
    let session_id = "7d0e3e4a-3c55-4c1e-9a43-2f8f1b6f9c10";
    let context = Context {
        app_version: Semver::new(0, 1, 7),
        os: Os::Macos,
        os_version: MajorMinor::parse("26.1"),
        arch: Arch::Aarch64,
        install_kind: InstallKind::MacBundle,
        locale: Locale::parse("nl-NL"),
        git_version: MajorMinor::parse("2.47"),
    };
    let start = Timestamp::parse("2026-11-28T20:58:12.123Z").map_or_else(Utc::now, |time| time.0);
    Batch {
        schema: transport::SCHEMA,
        batch_id: "0b6a3c8e-5f7d-4e21-8c3b-9d2e7f4a1b60".to_string(),
        install_id: "5e3f2a1b-8c7d-4e6f-9a0b-1c2d3e4f5a6b".to_string(),
        sent_at: Timestamp(start + chrono::Duration::minutes(10)),
        sessions: vec![transport::SessionBatch {
            session_id: session_id.to_string(),
            context,
            events: Event::samples()
                .into_iter()
                .enumerate()
                .map(|(index, event)| transport::WireEvent {
                    seq: index as u64 + 1,
                    at: Timestamp(start + chrono::Duration::seconds(index as i64)),
                    event,
                })
                .collect(),
        }],
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use serde_json::Value;

    use super::*;
    use crate::{
        event::{ActionName, Bucket, ModelName},
        panic::CodeLocation,
    };

    const SAMPLES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/samples.json");

    /// The website keeps a copy of this file as its fixture; regenerate it
    /// with `RYFT_UPDATE_TELEMETRY_SAMPLES=1` and copy it over when the
    /// catalog changes.
    #[test]
    fn samples_match_the_fixture() {
        let mut text = serde_json::to_string_pretty(&sample_batch()).unwrap();
        text.push('\n');
        if std::env::var_os("RYFT_UPDATE_TELEMETRY_SAMPLES").is_some() {
            fs::write(SAMPLES, &text).unwrap();
        }
        let fixture = fs::read_to_string(SAMPLES).unwrap();
        assert_eq!(
            fixture, text,
            "the catalog changed: run with RYFT_UPDATE_TELEMETRY_SAMPLES=1 and copy the file to ryft-web"
        );
    }

    #[test]
    fn samples_cover_every_event_and_optional_prop() {
        let samples = Event::samples();
        let names: BTreeSet<&str> = samples.iter().map(Event::name).collect();
        assert_eq!(names.len(), 29);
        let batch = serde_json::to_value(sample_batch()).unwrap();
        let events = batch["sessions"][0]["events"].as_array().unwrap();
        let keys = |name: &str| -> BTreeSet<String> {
            events
                .iter()
                .filter(|event| event["name"] == name)
                .flat_map(|event| event["props"].as_object().unwrap().keys().cloned())
                .collect()
        };
        let optional = [
            ("app_started", "previous_version"),
            ("session_ended", "diff_load_p50_ms"),
            ("session_ended", "diff_load_p95_ms"),
            ("error_shown", "error_kind"),
            ("clone_finished", "error_kind"),
            ("operation_finished", "error_kind"),
            ("operation_finished", "pull_strategy"),
            ("operation_finished", "amend"),
            ("operation_finished", "set_upstream"),
            ("operation_finished", "include_untracked"),
            ("operation_finished", "reset_mode"),
            ("operation_finished", "patch_kind"),
            ("operation_finished", "sequence"),
            ("operation_finished", "signed"),
            ("operation_finished", "rebase_todo"),
            ("ai_draft_finished", "error_kind"),
            ("ai_draft_finished", "model"),
            ("ai_draft_finished", "check"),
            ("ai_draft_finished", "content_type"),
            ("ai_draft_finished", "event_types"),
            ("ai_draft_finished", "events"),
            ("ai_draft_finished", "bytes"),
            ("ai_draft_finished", "provider_code"),
            ("ai_draft_finished", "incomplete_reason"),
        ];
        for (name, key) in optional {
            assert!(keys(name).contains(key), "{name}.{key}");
        }
    }

    /// Every string an event can carry is a fixed name, a bucket, a version,
    /// a code location, an action name or a model id: never free text.
    #[test]
    fn samples_carry_no_free_text() {
        fn check(value: &Value, key: &str) {
            match value {
                Value::String(text) => assert!(
                    Name::is_valid(text)
                        || Bucket::ALL.contains(&text.as_str())
                        || Semver::parse(text).is_some_and(|version| version.to_string() == *text)
                        || CodeLocation::is_valid(text)
                        || ActionName::is_valid(text)
                        || ModelName::is_valid(text),
                    "{key}: {text}"
                ),
                Value::Object(map) => {
                    for (key, value) in map {
                        assert!(Name::is_valid(key), "key {key}");
                        check(value, key);
                    }
                }
                Value::Array(values) => values.iter().for_each(|value| check(value, key)),
                _ => {}
            }
        }
        for event in Event::samples() {
            check(&serde_json::to_value(&event).unwrap(), event.name());
        }
    }
}
