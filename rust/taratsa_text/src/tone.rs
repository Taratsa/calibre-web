//! Sentence-tone scoring: sample -> classify -> per-book summary and emotions -> calibration -> store.
//!
//! The numbers the book page shows are decided here, in Rust, next to the model that produces them: the polarity
//! summary, the emotion routing and ranking rules, the corpus calibration and the ``sentiment_sentences.json`` store.
//! The backend's tone job (`rust/backend/src/tone_job.rs`) reads the OCR cache, points the models at their files and
//! drives the loop so the task can report progress.
//!
//! ``score`` is the mean polarity (positive probability - negative probability) of a book's sampled sentences,
//! shifted so the library's median book sits at 0 and scaled so its middle half reaches about -0.25..0.25, then
//! clipped to -1..1. The median sits well below 0 without the shift (the classifier calls most book sentences
//! neutral, and neutral rows lean slightly negative on Indonesian non-fiction), so an unshifted score would mark
//! almost every book "negative".

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use serde_json::{Map, Number, Value};

use crate::classifier;
use crate::constants::{
    EMOTION_MIN_SENTENCES, EMOTION_SAMPLE, SENTENCE_BOOK_BATCH, SENTENCE_TONE_VERSION,
    SENTENCE_WRITE_EVERY, SENTIMENT_SAMPLE, SENTIMENT_SAMPLE_MIN,
};
use crate::corpus::LanguageWords;
use crate::emotions;

/// One book as stored: the raw values every ``score`` is derived from, so a recalibration never needs the text.
#[derive(Clone, Debug, PartialEq)]
pub struct Record {
    mean: f64,
    positive_share: Option<f64>,
    sentences: usize,
    emotions: Vec<(String, f64)>,
    emotion_language: Option<String>,
}

impl Record {
    fn to_json(&self, shift: f64, scale: f64) -> Value {
        let mut map = Map::new();
        map.insert(
            "mean".to_string(),
            Number::from_f64(self.mean).map_or(Value::Null, Value::Number),
        );
        map.insert(
            "positive_share".to_string(),
            self.positive_share
                .and_then(Number::from_f64)
                .map_or(Value::Null, Value::Number),
        );
        map.insert("sentences".to_string(), Value::from(self.sentences));
        map.insert(
            "emotions".to_string(),
            Value::Array(
                self.emotions
                    .iter()
                    .map(|(label, share)| {
                        Value::Array(vec![
                            Value::String(label.clone()),
                            Number::from_f64(*share).map_or(Value::Null, Value::Number),
                        ])
                    })
                    .collect(),
            ),
        );
        map.insert(
            "emotion_language".to_string(),
            self.emotion_language
                .clone()
                .map_or(Value::Null, Value::String),
        );
        map.insert(
            "score".to_string(),
            Number::from_f64(round_to(score(self.mean, shift, scale), 4))
                .map_or(Value::Null, Value::Number),
        );
        Value::Object(map)
    }
}

/// Python's ``round(value, digits)``: correctly rounded on the exact binary value, ties to even. ``format!`` uses
/// the same rule, so the stored numbers do not move when the store is rewritten by the Rust pass.
fn round_to(value: f64, digits: usize) -> f64 {
    format!("{value:.digits$}")
        .parse()
        .expect("formatted float")
}

/// Linear-interpolated percentile of a non-empty sequence, `0 <= share <= 1`.
fn percentile(values: &[f64], share: f64) -> f64 {
    let mut ordered = values.to_vec();
    ordered.sort_by(f64::total_cmp);
    if ordered.len() == 1 {
        return ordered[0];
    }
    let position = share * (ordered.len() as f64 - 1.0);
    let low = position.floor() as usize;
    let high = (low + 1).min(ordered.len() - 1);
    let fraction = position - low as f64;
    ordered[low] + (ordered[high] - ordered[low]) * fraction
}

/// ``statistics.median``: the middle value, or the mean of the two middle ones.
fn median(values: &[f64]) -> f64 {
    let mut ordered = values.to_vec();
    ordered.sort_by(f64::total_cmp);
    let middle = ordered.len() / 2;
    if ordered.len() % 2 == 1 {
        ordered[middle]
    } else {
        (ordered[middle - 1] + ordered[middle]) / 2.0
    }
}

/// `(shift, scale)` that centre the corpus means on 0 and spread the middle half to +-0.25.
///
/// A flat corpus (no spread) falls back to scale 1; the scale is capped at 4 so a handful of uniform books cannot
/// turn a 0.01 difference into a full-strength verdict.
fn calibration(means: &[f64]) -> (f64, f64) {
    if means.is_empty() {
        return (0.0, 1.0);
    }
    let shift = -median(means);
    let half_spread = ((percentile(means, 0.9) - percentile(means, 0.1)) / 2.0).max(0.01);
    (shift, (0.25 / half_spread).min(4.0))
}

/// The book's tone in -1..1: calibrated mean polarity.
fn score(mean: f64, shift: f64, scale: f64) -> f64 {
    ((mean + shift) * scale).clamp(-1.0, 1.0)
}

/// The emotion model to use: English or Indonesian, from the Calibre tag, else from function words.
///
/// Emotion nets exist for these two languages only; an untagged book is decided on the sentences the tone sample
/// already holds (the library is overwhelmingly Indonesian, so the tie goes there).
fn emotion_language(
    languages: &[String],
    sentences: &[String],
    words: &LanguageWords,
) -> Option<String> {
    if languages.iter().any(|code| code == "eng") {
        return Some("en".to_string());
    }
    if languages.iter().any(|code| code == "ind" || code == "msa") {
        return Some("id".to_string());
    }
    let text = sentences.join(" ").to_lowercase();
    let count = |list: &[String]| -> usize {
        list.iter()
            .map(|word| text.matches(&format!(" {word} ")).count())
            .sum()
    };
    let indonesian = count(words.indonesian());
    let english = count(words.english());
    if (english as f64) > (indonesian as f64) * 1.5 {
        Some("en".to_string())
    } else if indonesian > 0 {
        Some("id".to_string())
    } else {
        None
    }
}

/// Which sentences the tone model calls positive or negative (not neutral).
///
/// The Indonesian emotion model was trained on tweets with no neutral class, so on an informational sentence it still
/// names an emotion; measured on 96 real book sentences it called 46 of them "sadness", including a computing manual
/// and a Dutch military text. Only sentences the tone model already finds emotionally loaded (24% of that sample)
/// may vote.
fn affective(probabilities: &[[f32; 3]]) -> Vec<bool> {
    probabilities
        .iter()
        .map(|row| row[0].max(row[2]) >= row[1])
        .collect()
}

/// A book's top three emotions among its labelled affective sentences, with shares of the labelled ones.
///
/// One label over half the votes is not a profile, it is the model's prior ("sadness" for Indonesian prose); the page
/// says "beragam" instead of pretending the book has one mood. Measured: 70% of the first 224 books topped out at
/// sadness, and 67% of the books with emotions had a top label over 50%.
fn rank_emotion_labels(labels: &[String]) -> Vec<(String, f64)> {
    let mut counts: Vec<(String, usize)> = Vec::new();
    for label in labels {
        if label == "neutral" {
            continue;
        }
        match counts.iter_mut().find(|(name, _)| name == label) {
            Some((_, count)) => *count += 1,
            None => counts.push((label.clone(), 1)),
        }
    }
    let total: usize = counts.iter().map(|(_, count)| count).sum();
    if total == 0 {
        return Vec::new();
    }
    counts.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
    counts.truncate(3);
    if counts[0].1 as f64 / total as f64 > 0.5 {
        return Vec::new();
    }
    counts
        .into_iter()
        .map(|(label, count)| (label, count as f64 / total as f64))
        .collect()
}

/// A book's top three emotions; needs at least ``EMOTION_MIN_SENTENCES`` affective sentences, because a handful of
/// votes is noise, not a tone.
fn dominant_emotions(
    sentences: &[String],
    probabilities: &[[f32; 3]],
    language: &str,
) -> Result<Vec<(String, f64)>, String> {
    let flags = affective(probabilities);
    let chosen: Vec<String> = sentences
        .iter()
        .zip(&flags)
        .filter(|(_, loaded)| **loaded)
        .map(|(sentence, _)| sentence.clone())
        .collect();
    if chosen.len() < EMOTION_MIN_SENTENCES {
        return Ok(Vec::new());
    }
    let take = chosen.len().min(EMOTION_SAMPLE);
    let labels = emotions::labels(&chosen[..take], language)?;
    Ok(rank_emotion_labels(&labels))
}

/// `2026-11-30T02:17:15+00:00`, the format Python's ``datetime.now(UTC).isoformat(timespec="seconds")`` writes.
pub fn timestamp_now() -> String {
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    let days = (seconds / 86_400) as i64;
    let rest = seconds % 86_400;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}+00:00",
        rest / 3600,
        (rest % 3600) / 60,
        rest % 60
    )
}

/// Days since 1970-01-01 to a civil date (Howard Hinnant's algorithm, valid for the whole proleptic Gregorian range).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let shifted = days + 719_468;
    let era = if shifted >= 0 {
        shifted
    } else {
        shifted - 146_096
    } / 146_097;
    let day_of_era = (shifted - era * 146_097) as u64;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era as i64 + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * month_prime + 2) / 5 + 1) as u32;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    } as u32;
    (if month <= 2 { year + 1 } else { year }, month, day)
}

/// Books already in the store at ``path``; another version or a missing file gives an empty map.
fn load_store(path: &std::path::Path) -> BTreeMap<String, Record> {
    let Ok(text) = fs::read_to_string(path) else {
        return BTreeMap::new();
    };
    let Ok(payload) = serde_json::from_str::<Value>(&text) else {
        return BTreeMap::new();
    };
    if payload.get("version").and_then(Value::as_u64) != Some(u64::from(SENTENCE_TONE_VERSION)) {
        return BTreeMap::new();
    }
    let Some(books) = payload.get("books").and_then(Value::as_object) else {
        return BTreeMap::new();
    };
    let mut stored = BTreeMap::new();
    for (key, value) in books {
        let Some(mean) = value.get("mean").and_then(Value::as_f64) else {
            continue;
        };
        let emotions = value
            .get("emotions")
            .and_then(Value::as_array)
            .map(|pairs| {
                pairs
                    .iter()
                    .filter_map(|pair| {
                        let label = pair.get(0)?.as_str()?.to_string();
                        let share = pair.get(1)?.as_f64()?;
                        Some((label, share))
                    })
                    .collect()
            })
            .unwrap_or_default();
        stored.insert(
            key.clone(),
            Record {
                mean,
                positive_share: value.get("positive_share").and_then(Value::as_f64),
                sentences: value.get("sentences").and_then(Value::as_u64).unwrap_or(0) as usize,
                emotions,
                emotion_language: value
                    .get("emotion_language")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            },
        );
    }
    stored
}

/// Ids of the books the store at ``path`` already holds at the current version; empty for a missing file or another
/// version, so a version bump rescoring everything still happens.
pub fn stored_book_ids(path: &std::path::Path) -> std::collections::HashSet<i64> {
    load_store(path)
        .keys()
        .filter_map(|key| key.parse().ok())
        .collect()
}

/// Scores books with the transformer models and keeps ``sentiment_sentences.json`` up to date.
///
/// Books are buffered so the classifier sees ~32 books' sentences per call (a convenient progress and write unit);
/// the store is rewritten every ``SENTENCE_WRITE_EVERY`` new books, merged with what the file already holds, so an
/// on-demand score made while a long pass runs is kept and an interrupted pass keeps its finished books.
pub struct Scorer {
    path: PathBuf,
    language: LanguageWords,
    current: BTreeMap<i64, Record>,
    batch: Vec<(i64, Vec<String>, Option<String>)>,
    written: usize,
}

impl Scorer {
    pub fn new(path: PathBuf, language: LanguageWords) -> Self {
        Self {
            path,
            language,
            current: BTreeMap::new(),
            batch: Vec::new(),
            written: 0,
        }
    }

    /// Sample and queue one book's text; False when it has too few usable sentences (or none cached).
    pub fn add(
        &mut self,
        book_id: i64,
        markup: &str,
        languages: &[String],
    ) -> Result<bool, String> {
        let sentences = classifier::sample_sentences(markup, book_id, SENTIMENT_SAMPLE);
        if sentences.len() < SENTIMENT_SAMPLE_MIN {
            return Ok(false);
        }
        let language = emotion_language(languages, &sentences, &self.language);
        self.batch.push((book_id, sentences, language));
        if self.batch.len() >= SENTENCE_BOOK_BATCH {
            self.flush()?;
        }
        Ok(true)
    }

    fn flush(&mut self) -> Result<(), String> {
        if self.batch.is_empty() {
            return Ok(());
        }
        let texts: Vec<String> = self
            .batch
            .iter()
            .flat_map(|(_, sentences, _)| sentences.iter().cloned())
            .collect();
        let probabilities = classifier::probabilities(&texts)?;
        let mut cursor = 0;
        for (book_id, sentences, language) in std::mem::take(&mut self.batch) {
            let rows = &probabilities[cursor..cursor + sentences.len()];
            cursor += sentences.len();
            let Some((mean, share)) = classifier::summarize(rows) else {
                continue;
            };
            let emotions = match &language {
                Some(code) => dominant_emotions(&sentences, rows, code)?,
                None => Vec::new(),
            };
            self.current.insert(
                book_id,
                Record {
                    mean: round_to(mean, 5),
                    positive_share: (sentences.len() >= SENTIMENT_SAMPLE_MIN)
                        .then(|| round_to(share, 4)),
                    sentences: sentences.len(),
                    emotions: emotions
                        .into_iter()
                        .map(|(label, share)| (label, round_to(share, 4)))
                        .collect(),
                    emotion_language: language,
                },
            );
        }
        if self.current.len() - self.written >= SENTENCE_WRITE_EVERY {
            self.write()?;
        }
        Ok(())
    }

    fn write(&mut self) -> Result<(), String> {
        let mut merged = load_store(&self.path);
        for (book_id, record) in &self.current {
            merged.insert(book_id.to_string(), record.clone());
        }
        let means: Vec<f64> = merged.values().map(|record| record.mean).collect();
        let (shift, scale) = calibration(&means);
        let books: Map<String, Value> = merged
            .into_iter()
            .map(|(key, record)| (key, record.to_json(shift, scale)))
            .collect();
        let mut payload = Map::new();
        payload.insert("version".to_string(), Value::from(SENTENCE_TONE_VERSION));
        payload.insert("built_at".to_string(), Value::String(timestamp_now()));
        payload.insert(
            "model".to_string(),
            Value::String("Horizon-Labs/multilingual-sentiment-small".to_string()),
        );
        payload.insert("books".to_string(), Value::Object(books));
        let temporary = self.path.with_file_name(format!(
            ".{}.{}.tmp",
            self.path
                .file_name()
                .map_or("tone", |name| name.to_str().unwrap_or("tone")),
            std::process::id()
        ));
        fs::write(&temporary, Value::Object(payload).to_string())
            .map_err(|error| error.to_string())?;
        fs::rename(&temporary, &self.path).map_err(|error| error.to_string())?;
        self.written = self.current.len();
        Ok(())
    }

    /// Books scored so far in this run.
    pub fn scored(&self) -> usize {
        self.current.len()
    }

    /// Flush the buffered books and write every record not yet stored, so a paused or stopped run loses nothing.
    pub fn checkpoint(&mut self) -> Result<(), String> {
        self.flush()?;
        if !self.current.is_empty() && self.current.len() != self.written {
            self.write()?;
        }
        Ok(())
    }

    /// Flush the last batch, write the store and return how many books got a record in this run.
    pub fn finish(&mut self) -> Result<usize, String> {
        self.checkpoint()?;
        Ok(self.current.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Vectors produced by the Python implementation these functions replace (`python3 -c`), so the port cannot drift
    // silently.
    #[test]
    fn rounding_matches_python() {
        let cases = [
            (2.5, 4, 2.5),
            (0.00005, 4, 0.0001),
            (0.12345, 4, 0.1235),
            (-0.12345, 4, -0.1235),
            (0.66665, 4, 0.6666),
            (0.66675, 4, 0.6667),
            (0.000049999, 4, 0.0),
            (1.0 / 3.0, 4, 0.3333),
            (-2.0 / 3.0, 4, -0.6667),
            (0.99995, 4, 1.0),
            (1_234.567_891, 4, 1234.5679),
            (0.12345, 5, 0.12345),
        ];
        for (value, digits, expected) in cases {
            assert_eq!(round_to(value, digits), expected, "{value} at {digits}");
        }
    }

    #[test]
    fn percentiles_match_python() {
        let values = [1.0, 2.0, 3.0, 4.0];
        for (share, expected) in [
            (0.0, 1.0),
            (0.1, 1.3),
            (0.25, 1.75),
            (0.5, 2.5),
            (0.9, 3.7),
            (1.0, 4.0),
        ] {
            let got = percentile(&values, share);
            assert!(
                (got - expected).abs() < 1e-12,
                "share {share}: {got} != {expected}"
            );
        }
    }

    #[test]
    fn calibration_matches_python() {
        assert_eq!(calibration(&[]), (0.0, 1.0));
        let (shift, scale) = calibration(&[0.5]);
        assert_eq!((shift, scale), (-0.5, 4.0));
        let means = [0.1, -0.2, 0.3, 0.0, 0.7, -0.05, 0.12, 0.33, -0.4, 0.02, 0.9];
        let (shift, scale) = calibration(&means);
        assert!((shift - -0.1).abs() < 1e-12, "shift {shift}");
        assert!(
            (scale - 0.555_555_555_555_555_6).abs() < 1e-12,
            "scale {scale}"
        );
        let (shift, scale) = calibration(&[-1.0, -0.5, 0.0, 0.5, 1.0]);
        assert_eq!((shift, scale), (0.0, 0.3125));
    }

    #[test]
    fn emotion_ranking_keeps_first_seen_on_ties() {
        let labels = ["sadness", "joy", "joy", "anger", "anger", "fear"]
            .map(str::to_string)
            .to_vec();
        // Two votes each for joy (first), anger and fear; joy and anger rank before fear by first appearance.
        assert_eq!(
            rank_emotion_labels(&labels),
            vec![
                ("joy".to_string(), 2.0 / 6.0),
                ("anger".to_string(), 2.0 / 6.0),
                ("sadness".to_string(), 1.0 / 6.0),
            ]
        );
        // A single label over half the votes is dropped.
        assert!(rank_emotion_labels(&vec!["sadness".to_string(); 6]).is_empty());
        assert!(rank_emotion_labels(&["neutral".to_string()]).is_empty());
    }

    fn temporary_store(name: &str) -> PathBuf {
        let directory =
            std::env::temp_dir().join(format!("tone-test-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&directory).expect("temp dir");
        directory.join("sentiment_sentences.json")
    }

    fn record(mean: f64) -> Record {
        Record {
            mean,
            positive_share: Some(0.5),
            sentences: 60,
            emotions: vec![("happy".to_string(), 0.75)],
            emotion_language: Some("id".to_string()),
        }
    }

    #[test]
    fn store_write_merges_and_is_version_gated() {
        let path = temporary_store("merge");
        std::fs::write(
            &path,
            r#"{"version":5,"books":{"9":{"mean":0.5,"positive_share":null,"sentences":60,"emotions":[],"emotion_language":null}}}"#,
        )
        .expect("seed store");
        let words = LanguageWords {
            ind: Vec::new(),
            eng: Vec::new(),
        };
        let mut scorer = Scorer::new(path.clone(), words);
        scorer.current.insert(7, record(0.2));
        scorer.write().expect("write");

        let payload: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("read store"))
                .expect("json");
        assert_eq!(payload["version"], 5);
        assert!(
            payload["built_at"]
                .as_str()
                .expect("built_at")
                .ends_with("+00:00")
        );
        // The existing book survives the merge; the new one gets a calibrated score from the two-record set.
        assert_eq!(payload["books"]["9"]["mean"], 0.5);
        assert_eq!(payload["books"]["7"]["mean"], 0.2);
        // Two means (0.2, 0.5): shift -0.35, spread 0.12 -> scale 25/12, so (0.2 - 0.35) * 25/12 = -0.3125.
        assert_eq!(payload["books"]["7"]["score"], -0.3125);
        assert_eq!(payload["books"]["7"]["emotions"][0][0], "happy");

        let loaded = load_store(&path);
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded["7"], record(0.2));

        // Another version is ignored wholesale and a record without a raw mean is dropped.
        std::fs::write(&path, r#"{"version":1,"books":{"9":{"mean":0.5}}}"#)
            .expect("other version");
        assert!(load_store(&path).is_empty());
        std::fs::write(
            &path,
            r#"{"version":5,"books":{"9":{},"8":{"mean":0.1,"positive_share":null,"sentences":60,"emotions":[],"emotion_language":null}}}"#,
        )
        .expect("legacy record");
        assert!(load_store(&path).contains_key("8"));
        assert!(!load_store(&path).contains_key("9"));
        std::fs::remove_dir_all(path.parent().expect("parent")).ok();
    }

    #[test]
    fn stored_ids_come_only_from_the_current_version() {
        let path = temporary_store("ids");
        assert!(stored_book_ids(&path).is_empty(), "no file, no ids");
        std::fs::write(
            &path,
            r#"{"version":5,"books":{"7":{"mean":0.1},"12":{"mean":-0.2},"x":{"mean":0.0},"9":{}}}"#,
        )
        .expect("store");
        assert_eq!(
            stored_book_ids(&path),
            [7, 12].into_iter().collect(),
            "a record without a mean or a non-numeric key is not a book"
        );
        std::fs::write(&path, r#"{"version":1,"books":{"7":{"mean":0.1}}}"#).expect("old version");
        assert!(
            stored_book_ids(&path).is_empty(),
            "another version is rescored"
        );
        std::fs::remove_dir_all(path.parent().expect("parent")).ok();
    }

    #[test]
    fn emotion_routing_follows_tags_then_function_words() {
        let words = LanguageWords {
            ind: vec!["dan".to_string(), "yang".to_string()],
            eng: vec!["the".to_string(), "and".to_string()],
        };
        assert_eq!(
            emotion_language(&["eng".to_string()], &[], &words),
            Some("en".to_string())
        );
        assert_eq!(
            emotion_language(&["msa".to_string()], &[], &words),
            Some("id".to_string())
        );
        assert_eq!(
            emotion_language(&[], &["the and the".to_string()], &words),
            Some("en".to_string())
        );
        assert_eq!(
            emotion_language(&[], &["dan yang dan".to_string()], &words),
            Some("id".to_string())
        );
        assert_eq!(emotion_language(&[], &["tanpa".to_string()], &words), None);
    }
}
