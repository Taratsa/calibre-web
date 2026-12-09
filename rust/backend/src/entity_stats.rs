//! Statistics of the entity-extraction job, the way [`crate::ocr_stats`] describes OCR: an append-only attempt log plus a
//! summary object attached to `corpus.json` (mostly for `/data`).
//!
//! `entity_attempts.jsonl` sits beside `entities.json` and gets one line per book the model actually read:
//! `{"at": "...", "book": 123, "version": 6, "outcome": "done", "sentences": 812, "chars": 140000, "requests": 4,
//! "wall_ms": 3100}` (a failure adds `"reason"`, and `wall_ms` covers everything up to that failure). Books skipped
//! because their stored record is already current are NOT logged: the log measures work, not coverage.
//!
//! The summary (`summarize` in [`compress`]) counts books, sentences and characters processed, the wall time spent and
//! the per-day series. The model runs on the remote NER host, so only the CALLER's view is measured: time from the first
//! request to the last for a book, and time over which the whole corpus was processed; GPU utilisation is not visible
//! from here and is deliberately not estimated.
//!
//! As with the OCR statistics, this object is public (it ends up in `corpus.json`), so only book DURATIONS and COUNTS
//! travel with it: no book titles and no host names.

use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

mod compress;
pub use compress::summary;

/// One finished book, as written to the log.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Attempt {
    /// UTC, RFC 3339 (the time the book finished).
    pub at: String,
    pub book: i64,
    /// `ENTITY_VERSION` the book was extracted with.
    pub version: u32,
    pub outcome: Outcome,
    /// Sentences handed to the model.
    pub sentences: u64,
    /// Characters of those sentences.
    pub chars: u64,
    /// HTTP requests sent for this book.
    pub requests: u64,
    /// Wall time from the first request for this book to the last answer.
    pub wall_ms: i64,
    /// Short cause, only for a failure.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    Done,
    Failed,
}

/// `entity_attempts.jsonl` beside the cache directory that holds `results/`.
pub fn log_path(cache_dir: &Path) -> Option<PathBuf> {
    Some(
        cache_dir
            .parent()?
            .join("analysis")
            .join("entity_attempts.jsonl"),
    )
}

/// Serializes writers so two lines cannot interleave.
static WRITE: Mutex<()> = Mutex::new(());

/// Append one attempt. Best effort: a logging failure only costs a statistic, never the extraction.
pub fn record(cache_dir: &Path, attempt: &Attempt) {
    let Some(path) = log_path(cache_dir) else {
        return;
    };
    let line = match serde_json::to_string(attempt) {
        Ok(line) => line,
        Err(error) => {
            tracing::warn!("[entities] could not serialize an attempt: {error}");
            return;
        }
    };
    let _guard = WRITE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(directory) = path.parent()
        && let Err(error) = fs::create_dir_all(directory)
    {
        tracing::warn!(
            "[entities] could not create {}: {error}",
            directory.display()
        );
        return;
    }
    match OpenOptions::new().create(true).append(true).open(&path) {
        Ok(mut file) => {
            if let Err(error) = writeln!(file, "{line}") {
                tracing::warn!("[entities] could not write {}: {error}", path.display());
            }
        }
        Err(error) => tracing::warn!("[entities] could not open {}: {error}", path.display()),
    }
}

/// Every readable attempt; malformed lines are skipped rather than failing the statistics.
pub fn read_log(path: &Path) -> Vec<Attempt> {
    match fs::read_to_string(path) {
        Ok(text) => text
            .lines()
            .filter(|line| !line.trim().is_empty())
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect(),
        Err(_) => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn attempt(book: i64, outcome: Outcome, sentences: u64) -> Attempt {
        Attempt {
            at: format!("2026-12-09T0{}.00:00Z", book.min(9)),
            book,
            version: 6,
            outcome,
            sentences,
            chars: sentences * 120,
            requests: sentences.div_ceil(256),
            wall_ms: 1_000 * book,
            reason: (outcome == Outcome::Failed).then(|| "NER_URL: connection refused".to_owned()),
        }
    }

    #[test]
    fn lines_round_trip_and_a_failure_keeps_its_reason_while_success_omits_it() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("ocr-cache/results");
        fs::create_dir_all(&cache).unwrap();
        record(&cache, &attempt(1, Outcome::Done, 512));
        record(&cache, &attempt(2, Outcome::Failed, 0));
        let path = log_path(&cache).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(
            !text.contains("\"reason\"\n") && text.contains("\"reason\":\"NER_URL"),
            "{text}"
        );
        let read = read_log(&path);
        assert_eq!(
            read,
            vec![
                attempt(1, Outcome::Done, 512),
                attempt(2, Outcome::Failed, 0)
            ]
        );
    }

    #[test]
    fn a_missing_or_damaged_log_reads_as_empty_or_partial() {
        let dir = tempfile::tempdir().unwrap();
        assert!(read_log(&dir.path().join("nope.jsonl")).is_empty());
        let path = dir.path().join("log.jsonl");
        fs::write(&path, "not json\n\n{\"at\":\"t\",\"book\":1,\"version\":6,\"outcome\":\"done\",\"sentences\":1,\"chars\":1,\"requests\":1,\"wall_ms\":1}\n").unwrap();
        assert_eq!(read_log(&path).len(), 1);
    }
}
