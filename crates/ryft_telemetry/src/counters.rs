//! Process-wide counters for things that happen too often for an event each:
//! logged errors, diff loads, selections. Any thread may count; telemetry
//! drains them on every flush.

use std::{
    collections::BTreeMap,
    sync::{
        Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use crate::{
    event::{Event, Name},
    panic::sanitize_location,
};

/// Distinct error locations kept per window; a loop logging from many
/// places can't grow the map without bound.
const MAX_ERROR_LOCATIONS: usize = 200;
/// Diff load times kept per window for the percentiles.
const MAX_DIFF_LOADS: usize = 10_000;

static ENABLED: AtomicBool = AtomicBool::new(false);
static COUNTERS: Mutex<Counters> = Mutex::new(Counters::new());

#[derive(Debug, Default, PartialEq)]
pub struct Counters {
    pub errors: BTreeMap<(&'static str, u32), u32>,
    pub diff_loads_ms: Vec<u64>,
    pub languages: BTreeMap<Name, u32>,
    pub repositories_shown: u32,
    pub commits_selected: u32,
    pub diffs_opened: u32,
}

impl Counters {
    const fn new() -> Counters {
        Counters {
            errors: BTreeMap::new(),
            diff_loads_ms: Vec::new(),
            languages: BTreeMap::new(),
            repositories_shown: 0,
            commits_selected: 0,
            diffs_opened: 0,
        }
    }

    /// `error_logged` events for this window's error locations, which share
    /// a sanitized location when only their file names survive.
    pub fn error_events(&self) -> Vec<Event> {
        let mut by_location = BTreeMap::new();
        for (&(file, line), &count) in &self.errors {
            *by_location
                .entry(sanitize_location(file, line))
                .or_insert(0u32) += count;
        }
        by_location
            .into_iter()
            .map(|(location, count)| Event::ErrorLogged { location, count })
            .collect()
    }
}

fn counters() -> MutexGuard<'static, Counters> {
    COUNTERS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Counting stays off until telemetry starts, so tests and opted-out users
/// collect nothing.
pub fn set_enabled(enabled: bool) {
    ENABLED.store(enabled, Ordering::Relaxed);
    if !enabled {
        drain();
    }
}

pub fn is_enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

fn count(update: impl FnOnce(&mut Counters)) {
    if is_enabled() {
        update(&mut counters());
    }
}

/// Counts a `log_err` at `file:line` (from `std::panic::Location`).
pub fn count_error(file: &'static str, line: u32) {
    count(|counters| {
        let full = counters.errors.len() >= MAX_ERROR_LOCATIONS;
        if let Some(count) = counters.errors.get_mut(&(file, line)) {
            *count = count.saturating_add(1);
        } else if !full {
            counters.errors.insert((file, line), 1);
        }
    });
}

/// Counts a diff that finished loading, with its highlighter language.
pub fn count_diff_load(duration: Duration, language: &'static str) {
    count(|counters| {
        counters.diffs_opened = counters.diffs_opened.saturating_add(1);
        if counters.diff_loads_ms.len() < MAX_DIFF_LOADS {
            counters
                .diff_loads_ms
                .push(u64::try_from(duration.as_millis()).unwrap_or(u64::MAX));
        }
        if Name::is_valid(language) {
            *counters.languages.entry(Name::new(language)).or_insert(0) += 1;
        }
    });
}

pub fn count_repository_shown() {
    count(|counters| counters.repositories_shown = counters.repositories_shown.saturating_add(1));
}

pub fn count_commit_selected() {
    count(|counters| counters.commits_selected = counters.commits_selected.saturating_add(1));
}

/// Takes the counts since the last drain.
pub fn drain() -> Counters {
    std::mem::take(&mut *counters())
}

/// The value below which `percent` of `values` fall, by nearest rank.
pub fn percentile(values: &[u64], percent: u32) -> Option<u64> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let rank = (sorted.len() * percent as usize).div_ceil(100).max(1);
    sorted.get(rank - 1).copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentiles_use_the_nearest_rank() {
        let values: Vec<u64> = (1..=100).collect();
        assert_eq!(percentile(&values, 50), Some(50));
        assert_eq!(percentile(&values, 95), Some(95));
        assert_eq!(percentile(&[7], 95), Some(7));
        assert_eq!(percentile(&[], 50), None);
    }
}
