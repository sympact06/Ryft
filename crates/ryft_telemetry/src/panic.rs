//! Code locations for panics and logged errors, the pending panic a crashed
//! session leaves behind, and the marker that reveals sessions which never
//! reached a clean quit.

use std::{fmt, fs, io, path::Path};

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

use crate::{Context, Timestamp, event::Thread, write_atomically};

const PANIC_FILE: &str = "panic.json";
const SESSION_FILE: &str = "session.json";

/// `<crate>/src/<file>:<line>`, or only the file name when the path could
/// reveal a folder on the user's computer.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CodeLocation(String);

impl CodeLocation {
    pub(crate) fn from_static(location: &'static str) -> CodeLocation {
        CodeLocation(location.to_string())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn is_valid(text: &str) -> bool {
        let Some((path, line)) = text.rsplit_once(':') else {
            return false;
        };
        text.len() <= 160
            && !line.is_empty()
            && line.chars().all(|character| character.is_ascii_digit())
            && !path.is_empty()
            && !path.starts_with('/')
            && !path.split('/').any(|part| part.is_empty() || part == "..")
            && path.chars().all(|character| {
                character.is_ascii_alphanumeric()
                    || matches!(character, '_' | '-' | '.' | '/' | '+')
            })
    }
}

impl fmt::Display for CodeLocation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl Serialize for CodeLocation {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for CodeLocation {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        if CodeLocation::is_valid(&text) {
            Ok(CodeLocation(text))
        } else {
            Err(de::Error::custom("not a code location"))
        }
    }
}

/// Reduces a source path from `std::panic::Location` to a location that
/// names only Ryft's or a dependency's code:
///
/// - workspace paths (`crates/ryft/src/x.rs`) become `ryft/src/x.rs`,
/// - cargo registry paths become `<crate>-<version>/src/…`,
/// - the standard library (`/rustc/<hash>/library/core/src/…`) becomes `core/src/…`,
/// - any other absolute path keeps only its file name.
pub fn sanitize_location(file: &str, line: u32) -> CodeLocation {
    let path = file.replace('\\', "/");
    let parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
    let absolute = path.starts_with('/') || path.get(1..3) == Some(":/");
    let file_name = parts.last().copied().unwrap_or("unknown");
    let kept: Vec<&str> = if let Some(registry) = parts
        .windows(2)
        .position(|pair| pair == ["registry", "src"])
    {
        // Skip `registry/src/<index>`.
        parts.get(registry + 3..).unwrap_or_default().to_vec()
    } else if let Some(library) = parts
        .iter()
        .position(|part| *part == "library")
        .filter(|_| parts.first() == Some(&"rustc"))
    {
        parts.get(library + 1..).unwrap_or_default().to_vec()
    } else if absolute {
        vec![file_name]
    } else {
        match parts.iter().position(|part| *part == "src") {
            Some(source) if source > 0 => parts[source - 1..].to_vec(),
            _ => vec![file_name],
        }
    };
    let candidate = format!("{}:{line}", kept.join("/"));
    if CodeLocation::is_valid(&candidate) {
        CodeLocation(candidate)
    } else {
        let fallback = format!("{file_name}:{line}");
        if CodeLocation::is_valid(&fallback) {
            CodeLocation(fallback)
        } else {
            CodeLocation(format!("unknown:{line}"))
        }
    }
}

/// A panic written by the panic hook, reported at the next launch.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PendingPanic {
    pub session_id: String,
    pub location: CodeLocation,
    pub thread: Thread,
    pub at: Timestamp,
}

/// Runs inside the panic hook, so it only writes a small file.
pub fn write_pending_panic(directory: &Path, panic: &PendingPanic) -> io::Result<()> {
    let text = serde_json::to_string(panic).map_err(io::Error::other)?;
    write_atomically(&directory.join(PANIC_FILE), text.as_bytes())
}

/// Reads and removes the pending panic.
pub fn take_pending_panic(directory: &Path) -> Option<PendingPanic> {
    take_json(&directory.join(PANIC_FILE))
}

/// Present while a session runs; finding one at launch means the previous
/// session ended without quitting.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionMarker {
    pub session_id: String,
    pub context: Context,
    pub started_at: Timestamp,
}

pub fn write_session_marker(directory: &Path, marker: &SessionMarker) -> io::Result<()> {
    let text = serde_json::to_string(marker).map_err(io::Error::other)?;
    write_atomically(&directory.join(SESSION_FILE), text.as_bytes())
}

pub fn take_session_marker(directory: &Path) -> Option<SessionMarker> {
    take_json(&directory.join(SESSION_FILE))
}

pub fn remove_session_marker(directory: &Path) -> io::Result<()> {
    match fs::remove_file(directory.join(SESSION_FILE)) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

fn take_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Option<T> {
    let text = fs::read_to_string(path).ok()?;
    if let Err(error) = fs::remove_file(path) {
        tracing::warn!("couldn't remove {}: {error}", path.display());
    }
    serde_json::from_str(&text)
        .map_err(|error| tracing::warn!("ignoring unreadable {}: {error}", path.display()))
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locations_keep_only_code_paths() {
        let cases = [
            ("crates/ryft/src/workspace.rs", "ryft/src/workspace.rs:12"),
            ("crates\\ryft_git\\src\\cli.rs", "ryft_git/src/cli.rs:12"),
            (
                "/Users/ada/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/gpui-component-0.9.1/src/list/list.rs",
                "gpui-component-0.9.1/src/list/list.rs:12",
            ),
            (
                "C:\\Users\\ada\\.cargo\\registry\\src\\index.crates.io-6f17d22bba15001f\\smol-2.0.2\\src\\lib.rs",
                "smol-2.0.2/src/lib.rs:12",
            ),
            (
                "/rustc/4eb161250e340c8f48f66e2b929ef4a5bed7c181/library/core/src/option.rs",
                "core/src/option.rs:12",
            ),
            ("/Users/ada/Secret Project/src/main.rs", "main.rs:12"),
            ("/home/ada/client-x/src/lib.rs", "lib.rs:12"),
        ];
        for (file, expected) in cases {
            assert_eq!(sanitize_location(file, 12).as_str(), expected, "{file}");
        }
    }

    #[test]
    fn pending_panic_is_taken_once() {
        let directory = tempfile::tempdir().unwrap();
        let panic = PendingPanic {
            session_id: "c0ffee00-0000-4000-8000-000000000000".to_string(),
            location: sanitize_location("crates/ryft/src/ryft.rs", 4),
            thread: Thread::Background,
            at: Timestamp::parse("2026-11-28T20:58:12.123Z").unwrap(),
        };
        write_pending_panic(directory.path(), &panic).unwrap();
        assert_eq!(take_pending_panic(directory.path()), Some(panic));
        assert_eq!(take_pending_panic(directory.path()), None);
    }
}
