//! Resource use of the Galeri scan, the way [`crate::ocr_stats`] describes OCR: an append-only log with one line per
//! file the scan worked on, and a summary for `corpus.json` (the `gallery` object, shown on `/data`).
//!
//! `<OCR cache dir>/../analysis/gallery_attempts.jsonl`:
//!
//! `{"at":"2026-12-21T19:02:11Z","book":702,"format":"pdf","outcome":"done","units":204,"photos":7,"wall_ms":881000,
//!   "render_ms":20400,"encode_ms":1900,"cpu_ms":96000,
//!   "engines":{"remote":{"units":150,"busy_ms":870000,"bytes":212000000,"retries":1},"local":{"units":54,"busy_ms":260000}}}`
//!
//! What is measured, and what is not:
//! - `busy_ms` of an engine is the time it spent on its pages as seen from here (a remote one includes the network and
//!   the server's own queue); the GPU or CPU load on a remote host is not visible from this process and is not estimated.
//! - `bytes` is request body put on the wire to remote engines and to TurboOCR's layout pass, every attempt counted.
//! - `cpu_ms` is this process's CPU time (user + system, children it waited for included, so poppler and ImageMagick
//!   are in it) over the file. It is the local compute cost: the in-process model, rendering and WebP encoding. It is
//!   read from `/proc/self/stat`; where that does not exist it is left out, never guessed.
//! - A file is scanned one at a time, so these deltas belong to that file. `units` are pages (PDF) or images (EPUB).
//!
//! The log carries no titles and no host names (an engine is `local` or `remote`), so the summary is safe to publish.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use taratsa_text::value::{Map, Value, list};

/// One engine kind's share of a file.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Engine {
    pub units: u64,
    pub busy_ms: u64,
    /// Request bytes sent (remote only).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub bytes: u64,
    /// Requests repeated after no answer (remote only).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub retries: u64,
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    /// Every unit of the file is finished.
    Done,
    /// Stopped (cancel, page limit, detector gone) with units left; a rerun resumes.
    Partial,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Attempt {
    /// UTC, RFC 3339 (when the file's turn ended).
    pub at: String,
    pub book: i64,
    pub format: String,
    pub outcome: Outcome,
    pub units: u64,
    pub photos: u64,
    pub wall_ms: u64,
    pub render_ms: u64,
    pub encode_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_ms: Option<u64>,
    #[serde(default)]
    pub engines: BTreeMap<String, Engine>,
    /// Pages an engine gave back because its server stopped answering.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub failovers: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// `<cache>/../analysis/gallery_attempts.jsonl`.
pub fn log_path(cache_dir: &Path) -> Option<PathBuf> {
    Some(
        cache_dir
            .parent()?
            .join("analysis")
            .join("gallery_attempts.jsonl"),
    )
}

/// Where the scan writes its log: beside the OCR cache, like the other jobs.
pub fn default_cache_dir() -> PathBuf {
    PathBuf::from(
        std::env::var("OCR_CACHE_DIR").unwrap_or_else(|_| "/config/ocr-cache/results".into()),
    )
}

static WRITE: Mutex<()> = Mutex::new(());

/// Append one attempt. Best effort: a log that cannot be written costs only a gap in the statistics.
pub fn record(cache_dir: &Path, attempt: &Attempt) {
    let Some(path) = log_path(cache_dir) else {
        return;
    };
    let Ok(line) = serde_json::to_string(attempt) else {
        return;
    };
    let _guard = WRITE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let written = path
        .parent()
        .map_or(Ok(()), fs::create_dir_all)
        .and_then(|()| OpenOptions::new().create(true).append(true).open(&path))
        .and_then(|mut file| writeln!(file, "{line}"));
    if let Err(error) = written {
        tracing::warn!("[galeri] could not append to {}: {error}", path.display());
    }
}

/// Every readable line; a damaged one is skipped.
pub fn read_log(path: &Path) -> Vec<Attempt> {
    fs::read_to_string(path)
        .map(|text| {
            text.lines()
                .filter(|line| !line.trim().is_empty())
                .filter_map(|line| serde_json::from_str(line).ok())
                .collect()
        })
        .unwrap_or_default()
}

/// CPU time of this process and the children it has waited for, in milliseconds (Linux only).
pub fn process_cpu_ms() -> Option<u64> {
    let stat = fs::read_to_string("/proc/self/stat").ok()?;
    // Fields after the parenthesised command name: state is 1st, utime 12th, stime 13th, cutime 14th, cstime 15th.
    let rest = stat.get(stat.rfind(')')? + 2..)?;
    let field = |n: usize| rest.split_whitespace().nth(n)?.parse::<u64>().ok();
    let ticks = field(11)? + field(12)? + field(13)? + field(14)?;
    // CLK_TCK is 100 on every Linux this runs on; `getconf CLK_TCK` agrees on the host and in the image.
    Some(ticks * 10)
}

fn day(attempt: &Attempt) -> String {
    attempt.at.get(..10).unwrap_or("").to_owned()
}

fn round(value: f64, places: i32) -> f64 {
    let factor = 10f64.powi(places);
    (value * factor).round() / factor
}

fn hours(ms: u64) -> f64 {
    round(ms as f64 / 3_600_000.0, 2)
}

/// The `gallery` object of `corpus.json`, or `Value::Null` when nothing was ever logged.
pub fn summary(cache_dir: &Path) -> Value {
    let Some(path) = log_path(cache_dir) else {
        return Value::Null;
    };
    let logged = read_log(&path);
    if logged.is_empty() {
        return Value::Null;
    }
    let mut result = Map::new();
    result.set("since", day(&logged[0]));
    result.set("last", logged.iter().map(day).max());
    result.set("files", logged.len());
    result.set(
        "files_done",
        logged.iter().filter(|a| a.outcome == Outcome::Done).count(),
    );
    result.set(
        "files_failed",
        logged
            .iter()
            .filter(|a| a.outcome == Outcome::Failed)
            .count(),
    );
    let units: u64 = logged.iter().map(|a| a.units).sum();
    let photos: u64 = logged.iter().map(|a| a.photos).sum();
    let wall: u64 = logged.iter().map(|a| a.wall_ms).sum();
    result.set("units", units);
    result.set("photos", photos);
    result.set("wall_hours", hours(wall));
    result.set(
        "units_per_second",
        if wall > 0 {
            round(units as f64 / (wall as f64 / 1000.0), 2)
        } else {
            0.0
        },
    );
    result.set(
        "render_hours",
        hours(logged.iter().map(|a| a.render_ms).sum()),
    );
    result.set(
        "encode_hours",
        hours(logged.iter().map(|a| a.encode_ms).sum()),
    );
    let measured: Vec<u64> = logged.iter().filter_map(|a| a.cpu_ms).collect();
    result.set("cpu_hours", hours(measured.iter().sum()));
    result.set("cpu_measured_files", measured.len());
    result.set("failovers", logged.iter().map(|a| a.failovers).sum::<u64>());

    // Per engine kind: what each piece of hardware carried.
    let mut kinds: BTreeMap<&str, Engine> = BTreeMap::new();
    for attempt in &logged {
        for (kind, engine) in &attempt.engines {
            let total = kinds.entry(kind.as_str()).or_default();
            total.units += engine.units;
            total.busy_ms += engine.busy_ms;
            total.bytes += engine.bytes;
            total.retries += engine.retries;
        }
    }
    let carried: u64 = kinds.values().map(|e| e.units).sum();
    result.set(
        "engines",
        Value::List(
            kinds
                .iter()
                .map(|(kind, e)| {
                    let seconds = e.busy_ms as f64 / 1000.0;
                    list([
                        Value::from(*kind),
                        Value::from(e.units),
                        Value::from(hours(e.busy_ms)),
                        Value::from(if seconds > 0.0 {
                            round(e.units as f64 / seconds, 2)
                        } else {
                            0.0
                        }),
                        Value::from(if carried > 0 {
                            round(e.units as f64 / carried as f64, 3)
                        } else {
                            0.0
                        }),
                        Value::from(e.bytes),
                        Value::from(e.retries),
                    ])
                })
                .collect(),
        ),
    );

    // Failure causes, grouped short, no host or path.
    let mut causes: BTreeMap<&'static str, usize> = BTreeMap::new();
    for attempt in logged.iter().filter(|a| a.outcome == Outcome::Failed) {
        *causes.entry(cause(attempt.reason.as_deref())).or_default() += 1;
    }
    let mut causes: Vec<(&'static str, usize)> = causes.into_iter().collect();
    causes.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    result.set(
        "causes",
        Value::List(
            causes
                .into_iter()
                .map(|(name, count)| list([Value::from(name), Value::from(count)]))
                .collect(),
        ),
    );

    // Per day: units, photos and wall hours, oldest first.
    let mut per_day: BTreeMap<String, (u64, u64, u64)> = BTreeMap::new();
    for attempt in &logged {
        let entry = per_day.entry(day(attempt)).or_default();
        entry.0 += attempt.units;
        entry.1 += attempt.photos;
        entry.2 += attempt.wall_ms;
    }
    result.set(
        "per_day",
        Value::List(
            per_day
                .into_iter()
                .map(|(day, (units, photos, wall))| {
                    list([
                        Value::from(day),
                        Value::from(units),
                        Value::from(photos),
                        Value::from(hours(wall)),
                    ])
                })
                .collect(),
        ),
    );
    Value::Map(result)
}

fn cause(reason: Option<&str>) -> &'static str {
    let Some(reason) = reason else {
        return "other";
    };
    if reason.contains("photo detector unreachable") || reason.contains("error sending request") {
        "detector unreachable"
    } else if reason.contains("remote detector answered") {
        "detector refused a page"
    } else if reason.contains("pdftoppm") || reason.contains("pdfinfo") || reason.contains("PDF") {
        "PDF unreadable"
    } else if reason.contains("EPUB") || reason.contains("zip") {
        "EPUB unreadable"
    } else {
        "other"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn attempt(book: i64, at: &str, outcome: Outcome, local: u64, remote: u64) -> Attempt {
        let mut engines = BTreeMap::new();
        if local > 0 {
            engines.insert(
                "local".to_owned(),
                Engine {
                    units: local,
                    busy_ms: local * 1_000,
                    ..Engine::default()
                },
            );
        }
        if remote > 0 {
            engines.insert(
                "remote".to_owned(),
                Engine {
                    units: remote,
                    busy_ms: remote * 4_000,
                    bytes: remote * 1_000_000,
                    retries: 1,
                },
            );
        }
        Attempt {
            at: at.to_owned(),
            book,
            format: "pdf".to_owned(),
            outcome,
            units: local + remote,
            photos: 2,
            wall_ms: 10_000,
            render_ms: 1_000,
            encode_ms: 500,
            cpu_ms: (outcome == Outcome::Done).then_some(7_000),
            engines,
            failovers: 0,
            reason: (outcome == Outcome::Failed).then(|| "photo detector unreachable".to_owned()),
        }
    }

    #[test]
    fn lines_round_trip_and_a_missing_or_damaged_log_reads_as_empty_or_partial() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("ocr-cache/results");
        record(
            &cache,
            &attempt(1, "2026-12-21T01:00:00Z", Outcome::Done, 6, 4),
        );
        let path = log_path(&cache).unwrap();
        assert_eq!(
            read_log(&path),
            vec![attempt(1, "2026-12-21T01:00:00Z", Outcome::Done, 6, 4)]
        );
        assert!(read_log(&dir.path().join("none.jsonl")).is_empty());
        fs::write(
            &path,
            format!(
                "garbage\n\n{}\n",
                serde_json::to_string(&attempt(2, "2026-12-21T02:00:00Z", Outcome::Done, 1, 0))
                    .unwrap()
            ),
        )
        .unwrap();
        assert_eq!(read_log(&path).len(), 1);
    }

    #[test]
    fn the_summary_splits_the_work_between_engines_and_counts_what_was_sent() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("ocr-cache/results");
        record(
            &cache,
            &attempt(1, "2026-12-21T01:00:00Z", Outcome::Done, 6, 4),
        );
        record(
            &cache,
            &attempt(2, "2026-12-22T01:00:00Z", Outcome::Failed, 0, 0),
        );
        let Value::Map(map) = summary(&cache) else {
            panic!("summary missing");
        };
        let get = |key: &str| map.0.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone());
        assert_eq!(get("files"), Some(Value::Int(2)));
        assert_eq!(get("files_failed"), Some(Value::Int(1)));
        assert_eq!(get("units"), Some(Value::Int(10)));
        assert_eq!(get("cpu_measured_files"), Some(Value::Int(1)));
        let Some(Value::List(engines)) = get("engines") else {
            panic!("engines missing");
        };
        assert_eq!(engines.len(), 2);
        // local first (alphabetical): 6 of 10 units = 0.6 share, no bytes; remote: 4 units, 4 MB, 1 retry.
        let Value::List(local) = &engines[0] else {
            panic!()
        };
        assert_eq!(local[0], Value::from("local"));
        assert_eq!(local[4], Value::from(0.6));
        let Value::List(remote) = &engines[1] else {
            panic!()
        };
        assert_eq!(remote[5], Value::from(4_000_000u64));
        assert_eq!(remote[6], Value::from(1u64));
        assert_eq!(
            get("causes"),
            Some(Value::List(vec![list([
                Value::from("detector unreachable"),
                Value::from(1usize)
            ])]))
        );
    }

    #[test]
    fn no_log_is_no_summary_and_cpu_time_reads_on_linux() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(summary(&dir.path().join("ocr-cache/results")), Value::Null);
        if cfg!(target_os = "linux") {
            assert!(process_cpu_ms().is_some());
        }
    }
}
