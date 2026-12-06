//! OCR statistics for the public `/data` page: an append-only log of every extraction attempt, and the summary built from
//! it plus the OCR cache.
//!
//! The cache already holds `processing_time_ms`, `page_count` and `pages_routed_to_ocr` of every PDF that succeeded, so
//! the throughput of past work comes from there. What the cache cannot hold is an attempt that did not produce a file: a
//! TurboOCR outage, an unreadable PDF, a timeout. Those, and the wall-clock time of every attempt (upload and queue
//! wait included, unlike `processing_time_ms`, which is the OCR server's own clock), are appended to
//! `<OCR cache dir>/../analysis/ocr_attempts.jsonl`, one JSON object per line:
//!
//! `{"at":"2026-12-06T10:21:44Z","book":26087,"format":"PDF","outcome":"ready","pages":14,"ocr_pages":14,
//!   "server_ms":26496,"wall_ms":27810}`
//!
//! `outcome` is `ready`, `unavailable` (retryable: a server or file problem), `no_text` (permanent for that file) or
//! `not_found`. A failed attempt has no page counts and carries a short `reason` instead. The log holds nothing about
//! readers, only about files, and a failed write is logged and never fails the extraction.
//!
//! [`summarize`] folds the cache and the log into the `ocr` object of `corpus.json`. Both inputs are optional: a missing
//! log only means the failure figures start later (`attempts.since`), never an error.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use taratsa_text::value::{Map, Value, list};

const LOG_NAME: &str = "ocr_attempts.jsonl";

/// Serialises appends from the worker threads, so two lines never interleave.
static APPEND: Mutex<()> = Mutex::new(());

/// How one attempt ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Ready,
    Unavailable,
    NoText,
    NotFound,
}

impl Outcome {
    const fn name(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Unavailable => "unavailable",
            Self::NoText => "no_text",
            Self::NotFound => "not_found",
        }
    }
}

/// One finished attempt, as written to the log.
#[derive(Debug, Clone)]
pub struct Attempt<'a> {
    pub book: i64,
    pub format: &'a str,
    pub outcome: Outcome,
    /// `(pages, pages sent to OCR, OCR server milliseconds)` of a successful PDF.
    pub pdf: Option<(i64, i64, i64)>,
    pub wall_ms: i64,
    /// Why it failed; truncated and stripped of line breaks before it is written.
    pub reason: Option<&'a str>,
}

/// Where the log lives for a given OCR cache directory (`<cache>/../analysis/ocr_attempts.jsonl`).
pub fn log_path(cache_dir: &Path) -> Option<PathBuf> {
    Some(cache_dir.parent()?.join("analysis").join(LOG_NAME))
}

/// A failure reason that fits on one log line and carries no path of the host.
fn short_reason(reason: &str) -> String {
    let one_line: String = reason
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(160)
        .collect();
    one_line.trim().to_owned()
}

fn line(at: &str, attempt: &Attempt<'_>) -> String {
    let mut object = serde_json::Map::new();
    object.insert("at".into(), at.into());
    object.insert("book".into(), attempt.book.into());
    object.insert("format".into(), attempt.format.into());
    object.insert("outcome".into(), attempt.outcome.name().into());
    if let Some((pages, ocr_pages, server_ms)) = attempt.pdf {
        object.insert("pages".into(), pages.into());
        object.insert("ocr_pages".into(), ocr_pages.into());
        object.insert("server_ms".into(), server_ms.into());
    }
    object.insert("wall_ms".into(), attempt.wall_ms.into());
    if let Some(reason) = attempt.reason {
        object.insert("reason".into(), short_reason(reason).into());
    }
    serde_json::Value::Object(object).to_string()
}

/// Append one attempt. Never fails the caller: a log that cannot be written costs only a gap in the statistics.
pub fn record(cache_dir: &Path, attempt: &Attempt<'_>) {
    let Some(path) = log_path(cache_dir) else {
        return;
    };
    let at = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
    let text = format!("{}\n", line(&at, attempt));
    let _guard = APPEND
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let written = path
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
        })
        .and_then(|mut file| file.write_all(text.as_bytes()));
    if let Err(error) = written {
        tracing::warn!(
            "could not append to the OCR attempt log {}: {error}",
            path.display()
        );
    }
}

// ------------------------------------------------------------------------------------------------- the summary

/// One PDF read from the cache. `day` is the date of the cache file's modification time.
struct CachedPdf {
    pages: i64,
    ocr_pages: i64,
    server_ms: i64,
    /// Size of the PDF file sent to the OCR server.
    bytes: i64,
    day: String,
    /// When the result was written (Unix milliseconds): the end of the request that produced it.
    finished_ms: i64,
}

/// One line of the log.
struct Logged {
    day: String,
    outcome: String,
    format: String,
    reason: String,
    wall_ms: i64,
}

/// Quantile by the nearest-rank rule over an already sorted slice; `0.5` is the median.
fn quantile(sorted: &[f64], q: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let index = ((sorted.len() as f64 - 1.0) * q).round() as usize;
    sorted[index.min(sorted.len() - 1)]
}

fn round(value: f64, places: i32) -> f64 {
    let factor = 10f64.powi(places);
    (value * factor).round() / factor
}

/// The day (`YYYY-MM-DD`, UTC) of a file time.
fn day_of(time: std::time::SystemTime) -> Option<String> {
    let seconds = time.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs();
    let stamp = chrono::DateTime::from_timestamp(i64::try_from(seconds).ok()?, 0)?;
    Some(stamp.format("%Y-%m-%d").to_string())
}

/// Every ready PDF of the cache with its timing. EPUB entries are skipped: extracting one is a local parse, so its
/// "processing time" says nothing about OCR.
fn read_cache(cache_dir: &Path) -> Vec<CachedPdf> {
    let Ok(entries) = std::fs::read_dir(cache_dir) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.ends_with(".json") || name.starts_with('.') {
            continue;
        }
        let Ok(bytes) = std::fs::read(entry.path()) else {
            continue;
        };
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
            continue;
        };
        if value["request"]["format"] != "PDF" || value["result"]["status"] != "ready" {
            continue;
        }
        let integer = |field: &str| value["result"][field].as_i64();
        let (Some(pages), Some(ocr_pages), Some(server_ms)) = (
            integer("page_count"),
            integer("pages_routed_to_ocr"),
            integer("processing_time_ms"),
        ) else {
            continue;
        };
        let Some((day, finished_ms)) = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|time| {
                let millis = time.duration_since(std::time::UNIX_EPOCH).ok()?.as_millis();
                Some((day_of(time)?, i64::try_from(millis).ok()?))
            })
        else {
            continue;
        };
        found.push(CachedPdf {
            pages,
            ocr_pages,
            server_ms,
            // The request records the size of the PDF that was sent: the bytes the OCR server received.
            bytes: value["request"]["size"].as_i64().unwrap_or(0).max(0),
            day,
            finished_ms,
        });
    }
    found
}

fn read_log(cache_dir: &Path) -> Vec<Logged> {
    let Some(path) = log_path(cache_dir) else {
        return Vec::new();
    };
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| {
            let value: serde_json::Value = serde_json::from_str(line).ok()?;
            let at = value["at"].as_str()?;
            Some(Logged {
                day: at.get(..10)?.to_owned(),
                outcome: value["outcome"].as_str()?.to_owned(),
                format: value["format"].as_str().unwrap_or("").to_owned(),
                reason: value["reason"].as_str().unwrap_or("").to_owned(),
                wall_ms: value["wall_ms"].as_i64().unwrap_or(0),
            })
        })
        .collect()
}

/// Groups a failure message into a few readable causes, so the public page can say "TurboOCR unreachable" instead of
/// listing 200 different URLs.
fn reason_group(reason: &str) -> &'static str {
    let lower = reason.to_lowercase();
    if lower.contains("request failed")
        || lower.contains("connect")
        || lower.contains("interrupted")
    {
        "Server OCR tidak terjangkau"
    } else if lower.contains("exceeded") || lower.contains("timed out") {
        "Melewati batas waktu"
    } else if lower.contains("incomplete")
        || lower.contains("failed mid-stream")
        || lower.contains("decode")
    {
        "Halaman gagal diproses"
    } else if lower.contains("not a pdf") || lower.contains("no text") || lower.contains("scanned")
    {
        "Berkas bukan PDF yang dapat dibaca"
    } else {
        "Sebab lain"
    }
}

fn day_series(days: &BTreeMap<String, (i64, i64)>, last: usize) -> Value {
    let skip = days.len().saturating_sub(last);
    Value::List(
        days.iter()
            .skip(skip)
            .map(|(day, (documents, pages))| {
                list([
                    Value::from(day.as_str()),
                    Value::from(*documents),
                    Value::from(*pages),
                ])
            })
            .collect(),
    )
}

/// Estimate request intervals from cache modification times and recorded processing durations.
/// Cache writes need not coincide exactly with server completion, and restored or rewritten files invalidate the estimate.
/// Overlapping estimated intervals are merged to avoid double-counting elapsed time.
fn merge_busy(pdfs: &[&CachedPdf]) -> (BTreeMap<String, f64>, f64, i64) {
    const DAY_MS: i64 = 86_400_000;
    let mut spans: Vec<(i64, i64)> = pdfs
        .iter()
        .map(|pdf| (pdf.finished_ms - pdf.server_ms, pdf.finished_ms))
        .collect();
    spans.sort_unstable();

    let mut merged: Vec<(i64, i64)> = Vec::new();
    for (start, end) in spans.iter().copied() {
        match merged.last_mut() {
            Some(last) if start <= last.1 => last.1 = last.1.max(end),
            _ => merged.push((start, end)),
        }
    }

    let mut by_day: BTreeMap<String, f64> = BTreeMap::new();
    let mut total = 0.0;
    for (start, end) in merged {
        total += (end - start) as f64 / 3_600_000.0;
        let mut at = start;
        while at < end {
            let day_start = at.div_euclid(DAY_MS) * DAY_MS;
            let stop = end.min(day_start + DAY_MS);
            if let Some(stamp) = chrono::DateTime::from_timestamp(day_start / 1000, 0) {
                *by_day
                    .entry(stamp.format("%Y-%m-%d").to_string())
                    .or_default() += (stop - at) as f64 / 3_600_000.0;
            }
            at = stop;
        }
    }

    // Sweep: a start adds one, an end removes one, and at the same instant the end goes first (back to back is not
    // overlap).
    let mut events: Vec<(i64, i64)> = spans
        .iter()
        .flat_map(|(start, end)| [(*start, 1), (*end, -1)])
        .collect();
    events.sort_unstable();
    let (mut running, mut peak) = (0_i64, 0_i64);
    for (_, change) in events {
        running += change;
        peak = peak.max(running);
    }
    (by_day, total, peak)
}

/// Resource estimates for retained OCR cache entries, not a complete history or GPU utilisation.
/// File sizes describe source PDFs, not measured network traffic. Interval estimates use cache modification times;
/// cache rewrites, missing results, failed requests and other server clients are not represented.
fn resources(ocr_pdfs: &[&CachedPdf], pdfs: &[CachedPdf]) -> Value {
    let bytes: i64 = ocr_pdfs.iter().map(|pdf| pdf.bytes).sum();
    let ocr_pages: i64 = ocr_pdfs.iter().map(|pdf| pdf.ocr_pages).sum();
    let request_hours: f64 = ocr_pdfs
        .iter()
        .map(|pdf| pdf.server_ms as f64 / 3_600_000.0)
        .sum();
    let (hours_by_day, busy_hours, parallel_peak) = merge_busy(ocr_pdfs);
    let busy_seconds = busy_hours * 3600.0;

    let first = pdfs.iter().map(|pdf| pdf.day.as_str()).min();
    let last = pdfs.iter().map(|pdf| pdf.day.as_str()).max();
    let span_days = match (first, last) {
        (Some(first), Some(last)) => chrono::NaiveDate::parse_from_str(first, "%Y-%m-%d")
            .ok()
            .zip(chrono::NaiveDate::parse_from_str(last, "%Y-%m-%d").ok())
            .map_or(0, |(a, b)| (b - a).num_days() + 1),
        _ => 0,
    };

    let mut map = Map::new();
    map.set("bytes_sent", bytes);
    map.set(
        "mb_per_second",
        round(
            if busy_seconds > 0.0 {
                bytes as f64 / 1_000_000.0 / busy_seconds
            } else {
                0.0
            },
            2,
        ),
    );
    map.set(
        "mb_per_100_pages",
        round(
            if ocr_pages > 0 {
                bytes as f64 / 1_000_000.0 / ocr_pages as f64 * 100.0
            } else {
                0.0
            },
            1,
        ),
    );
    map.set("busy_hours", round(busy_hours, 1));
    map.set("request_hours", round(request_hours, 1));
    map.set("parallel_peak", parallel_peak);
    map.set("first_day", first);
    map.set("last_day", last);
    map.set("span_days", span_days);
    map.set(
        "utilisation",
        round(
            if span_days > 0 {
                busy_hours / (span_days as f64 * 24.0)
            } else {
                0.0
            },
            3,
        ),
    );
    map.set(
        "busy_hours_per_day_average",
        round(
            if span_days > 0 {
                busy_hours / span_days as f64
            } else {
                0.0
            },
            2,
        ),
    );
    let mut busiest: Vec<(&String, &f64)> = hours_by_day.iter().collect();
    busiest.sort_by(|a, b| b.1.total_cmp(a.1).then(a.0.cmp(b.0)));
    map.set(
        "busiest",
        Value::List(
            busiest
                .into_iter()
                .take(5)
                .map(|(day, hours)| {
                    list([Value::from(day.as_str()), Value::from(round(*hours, 1))])
                })
                .collect(),
        ),
    );
    map.set(
        "hours_per_day",
        Value::List(
            hours_by_day
                .iter()
                .rev()
                .take(30)
                .rev()
                .map(|(day, hours)| {
                    list([Value::from(day.as_str()), Value::from(round(*hours, 2))])
                })
                .collect(),
        ),
    );
    Value::Map(map)
}

/// Bands use inclusive lower and exclusive upper bounds. Processing time is the OCR server's clock,
/// not wall time. Empty bands have zero total and median seconds, as with the existing speed summary.
fn breakdown(ocr_pdfs: &[&CachedPdf], bounds: &[i64], measure: fn(&CachedPdf) -> i64) -> Value {
    let mut times: Vec<Vec<f64>> = vec![Vec::new(); bounds.len()];
    for pdf in ocr_pdfs {
        let value = measure(pdf);
        if value < bounds[0] {
            continue;
        }
        let index = bounds.partition_point(|bound| *bound <= value) - 1;
        times[index].push(pdf.server_ms as f64 / 1000.0);
    }
    Value::List(
        times
            .into_iter()
            .enumerate()
            .map(|(index, mut seconds)| {
                seconds.sort_by(f64::total_cmp);
                let mut band = Map::new();
                band.set("min_inclusive", bounds[index]);
                band.set("max_exclusive", bounds.get(index + 1).copied());
                band.set("documents", seconds.len());
                band.set("total_seconds", round(seconds.iter().sum(), 1));
                band.set("median_seconds", round(quantile(&seconds, 0.5), 1));
                Value::Map(band)
            })
            .collect(),
    )
}

/// Breakdowns cover retained ready PDFs with positive OCR pages and server processing time only.
/// Page bands use the PDF's total page count, not its OCR page count. Size bands use recorded
/// source PDF bytes; absent, zero or invalid sizes are counted separately as missing.
fn breakdowns(ocr_pdfs: &[&CachedPdf]) -> Value {
    let mut result = Map::new();
    result.set(
        "by_page_count",
        breakdown(ocr_pdfs, &[0, 11, 51, 101, 501], |pdf| pdf.pages.max(0)),
    );
    result.set(
        "by_pdf_bytes",
        breakdown(
            ocr_pdfs,
            &[1, 1_000_000, 10_000_000, 50_000_000, 100_000_000],
            |pdf| pdf.bytes,
        ),
    );
    result.set(
        "pdf_bytes_missing_documents",
        ocr_pdfs.iter().filter(|pdf| pdf.bytes == 0).count(),
    );
    Value::Map(result)
}

/// The `ocr` object of `corpus.json`, or `Value::Null` when there is no OCR work to describe (no PDF in the cache and no
/// logged attempt), so a fresh install shows no empty panel.
pub fn summarize(cache_dir: &Path) -> Value {
    let pdfs = read_cache(cache_dir);
    let logged = read_log(cache_dir);
    if pdfs.is_empty() && logged.is_empty() {
        return Value::Null;
    }

    let mut result = Map::new();

    // Everything below that needs real OCR (a PDF that only had a text layer has no OCR pages and a tiny time).
    let ocr_pdfs: Vec<&CachedPdf> = pdfs
        .iter()
        .filter(|pdf| pdf.ocr_pages > 0 && pdf.server_ms > 0)
        .collect();
    let mut speeds: Vec<f64> = ocr_pdfs
        .iter()
        .map(|pdf| pdf.ocr_pages as f64 / (pdf.server_ms as f64 / 1000.0))
        .collect();
    speeds.sort_by(f64::total_cmp);
    let mut seconds: Vec<f64> = pdfs
        .iter()
        .map(|pdf| pdf.server_ms as f64 / 1000.0)
        .collect();
    seconds.sort_by(f64::total_cmp);

    let total_pages: i64 = pdfs.iter().map(|pdf| pdf.pages).sum();
    let ocr_pages: i64 = pdfs.iter().map(|pdf| pdf.ocr_pages).sum();
    let server_seconds: f64 = pdfs.iter().map(|pdf| pdf.server_ms as f64 / 1000.0).sum();
    let ocr_seconds: f64 = ocr_pdfs
        .iter()
        .map(|pdf| pdf.server_ms as f64 / 1000.0)
        .sum();

    let mut totals = Map::new();
    totals.set("documents", pdfs.len());
    totals.set("pages", total_pages);
    totals.set("ocr_pages", ocr_pages);
    totals.set("text_layer_pages", total_pages - ocr_pages);
    totals.set("ocr_documents", ocr_pdfs.len());
    totals.set("server_hours", round(server_seconds / 3600.0, 1));
    result.set("totals", totals);

    let mut speed = Map::new();
    speed.set("pages_per_second_p10", round(quantile(&speeds, 0.1), 2));
    speed.set("pages_per_second_median", round(quantile(&speeds, 0.5), 2));
    speed.set("pages_per_second_p90", round(quantile(&speeds, 0.9), 2));
    // The pooled rate weights big documents by their size, which is what "how fast is the whole backlog" asks.
    speed.set(
        "pages_per_second_overall",
        round(
            if ocr_seconds > 0.0 {
                ocr_pages as f64 / ocr_seconds
            } else {
                0.0
            },
            2,
        ),
    );
    speed.set(
        "seconds_per_document_median",
        round(quantile(&seconds, 0.5), 1),
    );
    speed.set(
        "seconds_per_document_p90",
        round(quantile(&seconds, 0.9), 1),
    );
    speed.set(
        "seconds_per_100_pages",
        round(
            if ocr_pages > 0 {
                ocr_seconds / ocr_pages as f64 * 100.0
            } else {
                0.0
            },
            1,
        ),
    );
    result.set("speed", speed);

    // The cache file's date is when its text was last written, so a book OCR'd again moves to the later day: the series
    // is "texts written per day", not an exact history.
    let mut by_day: BTreeMap<String, (i64, i64)> = BTreeMap::new();
    for pdf in &pdfs {
        let entry = by_day.entry(pdf.day.clone()).or_default();
        entry.0 += 1;
        entry.1 += pdf.ocr_pages;
    }
    result.set("per_day", day_series(&by_day, 30));

    result.set("resources", resources(&ocr_pdfs, &pdfs));
    result.set("ocr_document_breakdowns", breakdowns(&ocr_pdfs));

    let mut attempts = Map::new();
    let since = logged.iter().map(|entry| entry.day.as_str()).min();
    attempts.set("since", since);
    let counts = |outcome: &str| {
        logged
            .iter()
            .filter(|entry| entry.outcome == outcome)
            .count()
    };
    let ready = counts("ready");
    let unavailable = counts("unavailable");
    let no_text = counts("no_text");
    let not_found = counts("not_found");
    attempts.set("total", logged.len());
    attempts.set("ready", ready);
    attempts.set("unavailable", unavailable);
    attempts.set("no_text", no_text);
    attempts.set("not_found", not_found);
    let mut wall: Vec<f64> = logged
        .iter()
        .filter(|entry| entry.outcome == "ready" && entry.format == "PDF" && entry.wall_ms > 0)
        .map(|entry| entry.wall_ms as f64 / 1000.0)
        .collect();
    wall.sort_by(f64::total_cmp);
    attempts.set("wall_seconds_median", round(quantile(&wall, 0.5), 1));
    let mut causes: BTreeMap<&'static str, usize> = BTreeMap::new();
    for entry in logged.iter().filter(|entry| entry.outcome != "ready") {
        *causes.entry(reason_group(&entry.reason)).or_default() += 1;
    }
    let mut causes: Vec<(&'static str, usize)> = causes.into_iter().collect();
    causes.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    attempts.set(
        "causes",
        Value::List(
            causes
                .into_iter()
                .map(|(name, count)| list([Value::from(name), Value::from(count)]))
                .collect(),
        ),
    );
    let mut failed_days: BTreeMap<String, (i64, i64)> = BTreeMap::new();
    for entry in &logged {
        let day = failed_days.entry(entry.day.clone()).or_default();
        if entry.outcome == "ready" {
            day.0 += 1;
        } else {
            day.1 += 1;
        }
    }
    attempts.set(
        "per_day",
        Value::List(
            failed_days
                .iter()
                .rev()
                .take(14)
                .rev()
                .map(|(day, (ready, failed))| {
                    list([
                        Value::from(day.as_str()),
                        Value::from(*ready),
                        Value::from(*failed),
                    ])
                })
                .collect(),
        ),
    );
    result.set("attempts", attempts);
    Value::Map(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ocr_status::{CacheKey, cache_file_name};

    /// The cache file name of a document, exposed so a test can place a fixture where the reader looks for it.
    fn fixture_name(book_id: i64, format: &str) -> String {
        cache_file_name(&CacheKey {
            book_id,
            format,
            name: "fixture",
            size: 1,
            mtime_ns: 1,
        })
    }

    fn pdf_json(pages: i64, ocr: i64, ms: i64) -> String {
        format!(
            "{{\"request\":{{\"format\":\"PDF\"}},\"result\":{{\"status\":\"ready\",\"markdown_html\":\"x\",\"page_count\":{pages},\"pages_routed_to_ocr\":{ocr},\"processing_time_ms\":{ms}}}}}"
        )
    }

    /// A cache entry that also records the size of the PDF that was sent.
    fn sized_pdf_json(pages: i64, ocr: i64, ms: i64, size: i64) -> String {
        format!(
            "{{\"request\":{{\"format\":\"PDF\",\"size\":{size}}},\"result\":{{\"status\":\"ready\",\"markdown_html\":\"x\",\"page_count\":{pages},\"pages_routed_to_ocr\":{ocr},\"processing_time_ms\":{ms}}}}}"
        )
    }

    fn setup() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("ocr-cache").join("results");
        std::fs::create_dir_all(&cache).unwrap();
        (dir, cache)
    }

    #[test]
    fn an_attempt_is_one_json_line_without_host_details() {
        let attempt = Attempt {
            book: 7,
            format: "PDF",
            outcome: Outcome::Unavailable,
            pdf: None,
            wall_ms: 1200,
            reason: Some(
                "TurboOCR request failed: error sending request for url (http://100.73.167.16:8020/x)\nmore",
            ),
        };
        let text = line("2026-12-06T10:00:00Z", &attempt);
        assert!(
            !text.contains('\n'),
            "one attempt must stay on one line: {text}"
        );
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["outcome"], "unavailable");
        assert_eq!(value["book"], 7);
        assert!(
            value.get("pages").is_none(),
            "a failed attempt has no page counts"
        );
        assert!(value["reason"].as_str().unwrap().len() <= 160);
    }

    #[test]
    fn appended_attempts_come_back_from_the_log() {
        let (_dir, cache) = setup();
        record(
            &cache,
            &Attempt {
                book: 1,
                format: "PDF",
                outcome: Outcome::Ready,
                pdf: Some((10, 10, 5000)),
                wall_ms: 6000,
                reason: None,
            },
        );
        record(
            &cache,
            &Attempt {
                book: 2,
                format: "PDF",
                outcome: Outcome::Unavailable,
                pdf: None,
                wall_ms: 100,
                reason: Some("TurboOCR request failed"),
            },
        );
        let logged = read_log(&cache);
        assert_eq!(logged.len(), 2);
        assert_eq!(logged[0].outcome, "ready");
        assert_eq!(logged[1].outcome, "unavailable");
    }

    #[test]
    fn a_log_that_cannot_be_written_does_not_panic() {
        // The parent of the cache dir is a file, so neither the directory nor the log can be created.
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, "x").unwrap();
        record(
            &blocker.join("results"),
            &Attempt {
                book: 1,
                format: "PDF",
                outcome: Outcome::Ready,
                pdf: None,
                wall_ms: 1,
                reason: None,
            },
        );
    }

    #[test]
    fn nothing_to_describe_is_null() {
        let (_dir, cache) = setup();
        assert_eq!(summarize(&cache), Value::Null);
    }

    #[test]
    fn throughput_comes_from_the_cache_and_epubs_are_ignored() {
        let (_dir, cache) = setup();
        // 10 pages OCR'd in 5 s = 2 pages/s; 30 pages OCR'd in 5 s = 6; a text-layer PDF has no OCR pages.
        std::fs::write(cache.join(fixture_name(1, "PDF")), pdf_json(10, 10, 5000)).unwrap();
        std::fs::write(cache.join(fixture_name(2, "PDF")), pdf_json(30, 30, 5000)).unwrap();
        std::fs::write(cache.join(fixture_name(3, "PDF")), pdf_json(8, 0, 40)).unwrap();
        std::fs::write(
            cache.join(fixture_name(4, "EPUB")),
            "{\"request\":{\"format\":\"EPUB\"},\"result\":{\"status\":\"ready\",\"markdown_html\":\"x\",\"page_count\":900,\"pages_routed_to_ocr\":0,\"processing_time_ms\":300}}",
        )
        .unwrap();
        // A scanned-only marker and a file that is not JSON must not count either.
        std::fs::write(
            cache.join(fixture_name(5, "PDF")),
            "{\"request\":{\"format\":\"PDF\"},\"result\":{\"status\":\"scanned\",\"page_count\":4}}",
        )
        .unwrap();
        std::fs::write(cache.join("broken.json"), "not json").unwrap();

        let Value::Map(result) = summarize(&cache) else {
            panic!("expected a summary");
        };
        let get = |map: &Map, key: &str| {
            map.0
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.clone())
                .unwrap()
        };
        let Value::Map(totals) = get(&result, "totals") else {
            panic!()
        };
        assert_eq!(
            get(&totals, "documents"),
            Value::Int(3),
            "EPUB, scanned marker and junk are not counted"
        );
        assert_eq!(get(&totals, "pages"), Value::Int(48));
        assert_eq!(get(&totals, "ocr_pages"), Value::Int(40));
        assert_eq!(get(&totals, "text_layer_pages"), Value::Int(8));
        assert_eq!(get(&totals, "ocr_documents"), Value::Int(2));
        let Value::Map(speed) = get(&result, "speed") else {
            panic!()
        };
        // Pooled: 40 pages in 10 s of real OCR = 4 pages/s (the text-layer PDF's 40 ms is not OCR time).
        assert_eq!(get(&speed, "pages_per_second_overall"), Value::Float(4.0));
        assert_eq!(get(&speed, "seconds_per_100_pages"), Value::Float(25.0));
    }

    #[test]
    fn breakdowns_include_only_ocr_and_handle_boundaries_and_missing_sizes() {
        let (_dir, cache) = setup();
        for (id, pages, ocr, ms, size) in [
            (1, 10, 1, 1_000, 999_999),
            (2, 11, 1, 2_000, 1_000_000),
            (3, 50, 1, 4_000, 9_999_999),
            (4, 51, 1, 8_000, 10_000_000),
            (5, 101, 1, 16_000, 50_000_000),
            (6, 501, 1, 32_000, 100_000_000),
            (7, 5, 0, 100_000, 1_000_000),
            (8, 5, 1, 0, 1_000_000),
            (9, 5, 1, 3_000, 0),
        ] {
            std::fs::write(
                cache.join(fixture_name(id, "PDF")),
                sized_pdf_json(pages, ocr, ms, size),
            )
            .unwrap();
        }
        std::fs::write(cache.join(fixture_name(10, "PDF")), pdf_json(5, 1, 5_000)).unwrap();
        let Value::Map(result) = summarize(&cache) else {
            panic!()
        };
        let get = |map: &Map, key: &str| map.0.iter().find(|(k, _)| k == key).unwrap().1.clone();
        let Value::Map(breakdowns) = get(&result, "ocr_document_breakdowns") else {
            panic!()
        };
        assert_eq!(
            get(&breakdowns, "pdf_bytes_missing_documents"),
            Value::Int(2)
        );
        let Value::List(pages) = get(&breakdowns, "by_page_count") else {
            panic!()
        };
        let Value::List(sizes) = get(&breakdowns, "by_pdf_bytes") else {
            panic!()
        };
        let band = |entry: &Value, key: &str| {
            let Value::Map(map) = entry else { panic!() };
            get(map, key)
        };
        assert_eq!(band(&pages[0], "documents"), Value::Int(3));
        assert_eq!(band(&pages[0], "total_seconds"), Value::Float(9.0));
        assert_eq!(band(&pages[0], "median_seconds"), Value::Float(3.0));
        assert_eq!(band(&pages[1], "documents"), Value::Int(2));
        // Existing quantile convention chooses the upper middle value for an even count.
        assert_eq!(band(&pages[1], "median_seconds"), Value::Float(4.0));
        assert_eq!(band(&pages[2], "documents"), Value::Int(1));
        assert_eq!(band(&pages[3], "documents"), Value::Int(1));
        assert_eq!(band(&pages[4], "documents"), Value::Int(1));
        assert_eq!(band(&sizes[0], "max_exclusive"), Value::Int(1_000_000));
        assert_eq!(band(&sizes[1], "documents"), Value::Int(2));
        assert_eq!(band(&sizes[2], "documents"), Value::Int(1));
        assert_eq!(band(&sizes[3], "documents"), Value::Int(1));
        assert_eq!(band(&sizes[4], "documents"), Value::Int(1));
        assert_eq!(band(&sizes[4], "max_exclusive"), Value::Null);
    }

    #[test]
    fn resources_count_the_bytes_sent_and_the_busy_time_of_real_ocr_only() {
        let (_dir, cache) = setup();
        // Two cached OCR results and one PDF without OCR pages.
        std::fs::write(
            cache.join(fixture_name(1, "PDF")),
            sized_pdf_json(40, 40, 10_000, 20_000_000),
        )
        .unwrap();
        std::fs::write(
            cache.join(fixture_name(2, "PDF")),
            sized_pdf_json(20, 20, 10_000, 10_000_000),
        )
        .unwrap();
        // Exclude the text-layer PDF from the OCR-only source-size estimate.
        std::fs::write(
            cache.join(fixture_name(3, "PDF")),
            sized_pdf_json(8, 0, 30, 500_000_000),
        )
        .unwrap();

        let Value::Map(result) = summarize(&cache) else {
            panic!("expected a summary");
        };
        let get = |map: &Map, key: &str| {
            map.0
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.clone())
                .unwrap()
        };
        let Value::Map(resources) = get(&result, "resources") else {
            panic!("resources missing");
        };
        assert_eq!(get(&resources, "bytes_sent"), Value::Int(30_000_000));
        // 30 MB over 60 OCR pages = 0.5 MB per page = 50 MB per 100 pages.
        assert_eq!(get(&resources, "mb_per_100_pages"), Value::Float(50.0));
        // Cache writes can overlap and occur around midnight; intervals are only estimates.
        assert!(matches!(get(&resources, "hours_per_day"), Value::List(_)));
    }

    #[test]
    fn a_cache_with_no_real_ocr_has_zero_rates_not_a_division_by_zero() {
        let (_dir, cache) = setup();
        std::fs::write(
            cache.join(fixture_name(1, "PDF")),
            sized_pdf_json(8, 0, 30, 1_000_000),
        )
        .unwrap();
        let Value::Map(result) = summarize(&cache) else {
            panic!("expected a summary");
        };
        let Some((_, Value::Map(resources))) = result.0.iter().find(|(k, _)| k == "resources")
        else {
            panic!("resources missing");
        };
        let get = |key: &str| {
            resources
                .0
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.clone())
                .unwrap()
        };
        assert_eq!(get("bytes_sent"), Value::Int(0));
        assert_eq!(get("mb_per_second"), Value::Float(0.0));
        assert_eq!(get("mb_per_100_pages"), Value::Float(0.0));
    }

    #[test]
    fn failures_are_grouped_into_readable_causes() {
        assert_eq!(
            reason_group("TurboOCR request failed: error sending request for url (http://x)"),
            "Server OCR tidak terjangkau"
        );
        assert_eq!(
            reason_group("OCR processing exceeded 900 seconds"),
            "Melewati batas waktu"
        );
        assert_eq!(
            reason_group("TurboOCR result incomplete: 3/10 pages, 7 failed, ended=True"),
            "Halaman gagal diproses"
        );
        assert_eq!(
            reason_group("File is not a PDF"),
            "Berkas bukan PDF yang dapat dibaca"
        );
        assert_eq!(reason_group("something odd"), "Sebab lain");
    }

    #[test]
    fn attempt_counts_and_causes_summarise_the_log() {
        let (_dir, cache) = setup();
        std::fs::write(cache.join(fixture_name(1, "PDF")), pdf_json(10, 10, 5000)).unwrap();
        for (book, outcome, reason) in [
            (1, Outcome::Ready, None),
            (
                2,
                Outcome::Unavailable,
                Some("TurboOCR request failed: boom"),
            ),
            (
                3,
                Outcome::Unavailable,
                Some("TurboOCR request failed: boom"),
            ),
            (4, Outcome::NoText, Some("File is not a PDF")),
        ] {
            record(
                &cache,
                &Attempt {
                    book,
                    format: "PDF",
                    outcome,
                    pdf: (outcome == Outcome::Ready).then_some((10, 10, 5000)),
                    wall_ms: 6000,
                    reason,
                },
            );
        }
        let Value::Map(result) = summarize(&cache) else {
            panic!()
        };
        let get = |map: &Map, key: &str| {
            map.0
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.clone())
                .unwrap()
        };
        let Value::Map(attempts) = get(&result, "attempts") else {
            panic!()
        };
        assert_eq!(get(&attempts, "total"), Value::Int(4));
        assert_eq!(get(&attempts, "ready"), Value::Int(1));
        assert_eq!(get(&attempts, "unavailable"), Value::Int(2));
        assert_eq!(get(&attempts, "no_text"), Value::Int(1));
        let Value::List(causes) = get(&attempts, "causes") else {
            panic!()
        };
        assert_eq!(
            causes[0],
            list([Value::from("Server OCR tidak terjangkau"), Value::Int(2)]),
            "the most frequent cause comes first"
        );
    }
}
