//! The `entities` object of `corpus.json`: what the entity job did, from its attempt log only.
//!
//! Unit: books and sentences the model actually read, the wall time a book took (from its first request to the last
//! answer, so the remote queue and the network are inside it), and the per-day series. GPU utilisation on the NER host is
//! NOT visible from this process and is not estimated. The whole corpus's "busy hours" is the sum of the book wall times,
//! which on a parallel run exceeds the elapsed time; both are reported.

use super::{Attempt, Outcome, read_log};
use std::collections::BTreeMap;
use std::path::Path;
use taratsa_text::value::{Map, Value, list};

/// The `entities` object of `corpus.json`, or `Value::Null` when no entity extraction was ever logged.
pub fn summary(cache_dir: &Path) -> Value {
    let Some(path) = super::log_path(cache_dir) else {
        return Value::Null;
    };
    let logged = read_log(&path);
    if logged.is_empty() {
        return Value::Null;
    }
    let done: Vec<&Attempt> = logged
        .iter()
        .filter(|attempt| attempt.outcome == Outcome::Done)
        .collect();
    let mut result = Map::new();
    result.set("since", day(&logged[0]));
    result.set("last", logged.iter().map(day).max());
    result.set("version", logged.iter().map(|a| a.version).max());
    result.set("books", done.len());
    result.set("failed", logged.len() - done.len());
    let sentences: u64 = done.iter().map(|a| a.sentences).sum();
    let chars: u64 = done.iter().map(|a| a.chars).sum();
    result.set("sentences", sentences);
    result.set("million_chars", round(chars as f64 / 1e6, 1));
    let requests: u64 = done.iter().map(|a| a.requests).sum();
    result.set("requests", requests);
    result.set(
        "sentences_per_book_mean",
        mean(done.iter().map(|a| a.sentences as f64), done.len()),
    );
    result.set(
        "requests_per_book_mean",
        mean(done.iter().map(|a| a.requests as f64), done.len()),
    );

    // Per-book wall time: median and the tail, plus a pooled rate that weights a long book more than a short one.
    let mut wall: Vec<f64> = done.iter().map(|a| a.wall_ms as f64 / 1000.0).collect();
    wall.sort_by(f64::total_cmp);
    result.set("book_seconds_median", quantile(&wall, 0.5));
    result.set("book_seconds_p90", quantile(&wall, 0.9));
    let busy: f64 = wall.iter().sum();
    result.set("busy_hours", round(busy / 3600.0, 2));
    result.set(
        "sentences_per_second",
        if busy > 0.0 {
            round(sentences as f64 / busy, 0)
        } else {
            0.0
        },
    );
    result.set("book_seconds_mean", mean(wall.iter().copied(), wall.len()));

    // Failure causes, grouped short, most frequent first.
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

    // Per day: books, sentences and busy time, oldest first.
    let mut per_day: BTreeMap<String, (u64, u64, f64)> = BTreeMap::new();
    for attempt in &done {
        let entry = per_day.entry(day(attempt)).or_default();
        entry.0 += 1;
        entry.1 += attempt.sentences;
        entry.2 += attempt.wall_ms as f64 / 1000.0;
    }
    result.set(
        "per_day",
        Value::List(
            per_day
                .into_iter()
                .map(|(day, (books, sentences, seconds))| {
                    list([
                        Value::from(day),
                        Value::from(books),
                        Value::from(sentences),
                        Value::from(round(seconds / 3600.0, 2)),
                    ])
                })
                .collect(),
        ),
    );
    Value::Map(result)
}

/// `YYYY-MM-DD` of an attempt's timestamp (`at` is RFC 3339, written by the job).
fn day(attempt: &Attempt) -> String {
    attempt.at.get(..10).unwrap_or("").to_owned()
}

fn mean(values: impl Iterator<Item = f64>, count: usize) -> f64 {
    if count == 0 {
        return 0.0;
    }
    round(values.sum::<f64>() / count as f64, 1)
}

fn quantile(sorted: &[f64], q: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let index = ((sorted.len() as f64 - 1.0) * q).round() as usize;
    round(sorted[index.min(sorted.len() - 1)], 1)
}

fn round(value: f64, places: i32) -> f64 {
    let factor = 10f64.powi(places);
    (value * factor).round() / factor
}

/// A few cause buckets, like the OCR page does: no host or book detail is shown.
fn cause(reason: Option<&str>) -> &'static str {
    let Some(reason) = reason else {
        return "other";
    };
    if reason.contains("NER_URL") || reason.contains("error sending request") {
        "NER server unreachable"
    } else if reason.contains("HTTP") {
        "NER server refused the request"
    } else if reason.contains("mention rows") || reason.contains("bad JSON") {
        "NER response unreadable"
    } else {
        "other"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn attempt(book: i64, at: &str, sentences: u64, seconds: i64) -> Attempt {
        Attempt {
            at: at.to_owned(),
            book,
            version: 6,
            outcome: Outcome::Done,
            sentences,
            chars: sentences * 120,
            requests: sentences.div_ceil(256),
            wall_ms: seconds * 1000,
            reason: None,
        }
    }

    #[test]
    fn the_summary_counts_what_was_read_and_rates_it_against_wall_time() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("ocr-cache/results");
        std::fs::create_dir_all(&cache).unwrap();
        super::super::record(&cache, &attempt(1, "2026-12-09T08:00:00Z", 512, 2));
        super::super::record(&cache, &attempt(2, "2026-12-09T09:00:00Z", 1024, 4));
        super::super::record(&cache, &attempt(4, "2026-12-09T09:30:00Z", 768, 3));
        let mut failed = attempt(3, "2026-12-10T08:00:00Z", 0, 1);
        failed.outcome = Outcome::Failed;
        failed.requests = 1;
        failed.reason = Some("http://ner:8085: error sending request".to_owned());
        super::super::record(&cache, &failed);

        let Value::Map(map) = summary(&cache) else {
            panic!("not a map")
        };
        let get = |key: &str| {
            map.0
                .iter()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value.clone())
                .unwrap_or(Value::Null)
        };
        assert_eq!(get("books"), Value::Int(3));
        assert_eq!(get("failed"), Value::Int(1));
        assert_eq!(get("sentences"), Value::Int(2304));
        assert_eq!(get("requests"), Value::Int(9));
        assert_eq!(get("book_seconds_median"), Value::Float(3.0));
        assert_eq!(get("busy_hours"), Value::Float(0.0)); // 9 s rounds to 0.00 h
        assert_eq!(get("sentences_per_second"), Value::Float(256.0));
        assert_eq!(get("since"), Value::Str("2026-12-09".to_owned()));
        assert_eq!(get("last"), Value::Str("2026-12-10".to_owned()));
        assert_eq!(
            get("causes"),
            Value::List(vec![list([
                Value::from("NER server unreachable"),
                Value::from(1_i64)
            ])])
        );
        // Only books the model actually read count; the failed one on the 10th has no entry of its own.
        assert_eq!(
            get("per_day"),
            Value::List(vec![list([
                Value::from("2026-12-09"),
                Value::from(3_i64),
                Value::from(2304_i64),
                Value::from(0.0)
            ])])
        );
    }

    #[test]
    fn no_log_means_no_object() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(summary(dir.path()), Value::Null);
    }
}
