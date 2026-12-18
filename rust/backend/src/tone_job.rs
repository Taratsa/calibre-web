//! Sentence-tone scoring for the Rust queue: `POST /sentiment/run`, `POST /sentiment/book/<id>` and the job behind them.
//!
//! Port of `cps/sentiment_store.py::score_books` and `cps/tasks/sentiment.py` (`score_library`, `TaskSentenceTone`). The
//! scoring itself (deterministic 60-sentence sample, ONNX inference, emotion routing, calibration and the incremental
//! `sentiment_sentences.json` writes) is `taratsa_text::tone::Scorer`; this module reads the cached text, points the
//! models at their files and reports progress once per book.
//!
//! Models: `<SENTIMENT_MODEL_ROOT>/{sentiment,emotion_id,emotion_en}`; the root defaults to `sentiment_model/` beside the
//! static directory (`/app/calibre-web/assets/sentiment_model` in the image). ONNX Runtime comes from `ORT_DYLIB_PATH` and
//! `SENTIMENT_THREADS` (default 4) sets its intra-op threads.

use crate::AppState;
use crate::analysis_job::{
    Entry, analysis_directory, authorize, cached_markup, json_response, load_entries,
};
use crate::jobs::{Ctx, Job, JobResult};
use axum::extract::{Path as UrlPath, Request, State};
use axum::http::StatusCode;
use axum::response::Response;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use taratsa_text::tone::{Scorer, stored_book_ids};
use taratsa_text::{classifier, data, emotions};

fn tone_priority(
    id: i64,
    previous: &std::collections::HashSet<i64>,
    current: &std::collections::HashSet<i64>,
) -> u8 {
    if current.contains(&id) {
        2
    } else {
        u8::from(previous.contains(&id))
    }
}

/// The directories of the three models below the model root.
struct Models {
    sentiment: PathBuf,
    emotion_id: PathBuf,
    emotion_en: PathBuf,
}

impl Models {
    fn at(root: &Path) -> Self {
        Self {
            sentiment: root.join("sentiment"),
            emotion_id: root.join("emotion_id"),
            emotion_en: root.join("emotion_en"),
        }
    }

    /// Whether the ONNX model files are present and ONNX Runtime can be found (`configured()`).
    fn configured(&self) -> bool {
        let files = [
            self.sentiment.join("onnx").join("model_quantized.onnx"),
            self.emotion_id.join("model_quantized.onnx"),
            self.emotion_en.join("model_quantized.onnx"),
        ];
        files.iter().all(|file| file.is_file())
            && std::env::var_os("ORT_DYLIB_PATH").is_some_and(|value| !value.is_empty())
    }
}

/// Where the models live: `SENTIMENT_MODEL_ROOT`, else `sentiment_model/` beside the static directory.
pub fn model_root(static_directory: &Path) -> PathBuf {
    std::env::var_os("SENTIMENT_MODEL_ROOT")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            static_directory.parent().map_or_else(
                || PathBuf::from("/app/calibre-web/assets/sentiment_model"),
                |parent| parent.join("sentiment_model"),
            )
        })
}

/// `TaskSentenceTone`: score every book with cached text, or only `book_ids`.
///
/// The whole-library run can be paused: at a book boundary it writes what it has scored, drops its scorer and hands
/// itself back to the queue with the book list and the index of the next book, so a resume continues there and the
/// queue is free for other tasks in between.
pub struct SentenceTone {
    pub metadata_db: PathBuf,
    pub book_path: PathBuf,
    pub cache_directory: PathBuf,
    pub model_root: PathBuf,
    pub book_ids: Option<Vec<i64>>,
    /// The books of this run, read when it first starts; kept across a pause so the run is one pass over one list.
    entries: Option<Vec<Entry>>,
    /// Index of the first book not yet handled.
    next: usize,
    /// Books that got a record in the runs before the last pause.
    scored: usize,
}

/// How one stretch of work ended.
enum Step {
    Done(usize),
    Paused,
    Stopped,
}

impl SentenceTone {
    pub fn new(
        metadata_db: PathBuf,
        book_path: PathBuf,
        cache_directory: PathBuf,
        model_root: PathBuf,
        book_ids: Option<Vec<i64>>,
    ) -> Self {
        Self {
            metadata_db,
            book_path,
            cache_directory,
            model_root,
            book_ids,
            entries: None,
            next: 0,
            scored: 0,
        }
    }

    /// `score_books`: score from the current position until the end, a pause or a cancel; the stored file is
    /// written at each of those.
    fn step(&mut self, ctx: &Ctx) -> Result<Step, String> {
        let models = Models::at(&self.model_root);
        if !models.configured() {
            return Err(format!(
                "sentiment models not found in {}",
                self.model_root.display()
            ));
        }
        classifier::configure(&models.sentiment.to_string_lossy());
        emotions::configure("id", &models.emotion_id.to_string_lossy());
        emotions::configure("en", &models.emotion_en.to_string_lossy());
        let store = analysis_directory(&self.cache_directory)?.join("sentiment_sentences.json");
        if self.entries.is_none() {
            let previous = crate::analysis_job::result_ids(&store, "books");
            let current = stored_book_ids(&store);
            let mut entries = load_entries(&self.metadata_db, self.book_ids.as_deref(), false)?;
            crate::analysis_job::prioritize(&mut entries, |entry| {
                (tone_priority(entry.id, &previous, &current), entry.id)
            });
            self.entries = Some(entries);
        }
        let total = self.entries.as_ref().map_or(0, Vec::len);
        // A fresh scorer per stretch: it merges into whatever the file holds when it writes, so a record another task
        // stored while this one was paused is never overwritten by a stale copy.
        // A library pass skips books the store already holds at this version: they are not scored again. The
        // per-book button (`book_ids`) always rescores its book. Read per stretch, so a resume sees what others stored.
        let done_before = if self.book_ids.is_none() {
            stored_book_ids(&store)
        } else {
            std::collections::HashSet::new()
        };
        let mut scorer = Scorer::new(store, data::language_words());
        while self.next < total {
            if ctx.cancelled() {
                scorer.checkpoint()?;
                self.scored += scorer.scored();
                return Ok(Step::Stopped);
            }
            if ctx.pause_requested() {
                scorer.checkpoint()?;
                self.scored += scorer.scored();
                ctx.message(format!("Paused at {} of {total} books", self.next));
                return Ok(Step::Paused);
            }
            let entry = self
                .entries
                .as_ref()
                .map(|entries| entries[self.next].clone());
            if let Some(entry) = entry
                && !done_before.contains(&entry.id)
                && let Some(markup) = cached_markup(&self.book_path, &self.cache_directory, &entry)
            {
                scorer.add(entry.id, &markup, &entry.languages)?;
            }
            self.next += 1;
            // The store is only rewritten every 200 books, so this is the first sign of movement.
            ctx.progress(self.next as f64 / total as f64);
            ctx.message(format!(
                "Scoring sentence tone: {} of {total} books",
                self.next
            ));
        }
        scorer.finish()?;
        self.scored += scorer.scored();
        Ok(Step::Done(self.scored))
    }
}

impl Job for SentenceTone {
    fn name(&self) -> String {
        "Sentence tone".to_owned()
    }

    /// The per-book button's task is tiny and hidden; only the library pass has controls.
    fn cancellable(&self) -> bool {
        self.book_ids.is_none()
    }

    fn pausable(&self) -> bool {
        self.book_ids.is_none()
    }

    fn run(self: Box<Self>, ctx: &Ctx) -> Result<(), String> {
        match self.run_resumable(ctx) {
            JobResult::Completed(result) => result,
            JobResult::Paused(_) => Err("paused outside the queue".to_owned()),
        }
    }

    fn run_resumable(mut self: Box<Self>, ctx: &Ctx) -> JobResult {
        ctx.message("Scoring sentence tone");
        match self.step(ctx) {
            Ok(Step::Done(books)) => {
                ctx.progress(1.0);
                ctx.message(format!("Sentence tone complete: {books} books"));
                JobResult::Completed(Ok(()))
            }
            Ok(Step::Stopped) => JobResult::Completed(Ok(())),
            Ok(Step::Paused) => JobResult::Paused(self),
            Err(error) => JobResult::Completed(Err(error)),
        }
    }
}

async fn queue(
    state: Arc<AppState>,
    request: Request,
    book_id: Option<i64>,
    message: &'static str,
) -> Response {
    let (parts, body) = request.into_parts();
    let body = axum::body::to_bytes(body, 16 * 1024 * 1024)
        .await
        .unwrap_or_default();
    let admin = match authorize(&state, &parts.headers, &body, parts.uri.path()).await {
        Ok(admin) => admin,
        Err(response) => return *response,
    };
    let settings = match state.settings().await {
        Ok(settings) => settings,
        Err(error) => {
            return json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"success": false, "message": error}),
            );
        }
    };
    if settings.use_google_drive {
        return json_response(
            StatusCode::OK,
            json!({"success": false, "message": "Sentence tone does not support Google Drive libraries"}),
        );
    }
    let job = SentenceTone::new(
        settings.metadata_db(),
        settings.book_path().to_owned(),
        state.ocr_cache_directory.clone(),
        model_root(&state.static_directory),
        book_id.map(|id| vec![id]),
    );
    // The per-book button's task is hidden: it is listed while it waits and runs and then forgotten.
    let task_id = state.queue().add(Some(&admin.name), job, book_id.is_some());
    json_response(
        StatusCode::OK,
        json!({"success": true, "message": message, "task_id": task_id.to_string()}),
    )
}

/// `POST /sentiment/run` (`queue_sentence_tone`): score the whole library.
pub async fn run_handler(State(state): State<Arc<AppState>>, request: Request) -> Response {
    queue(state, request, None, "Sentence tone queued").await
}

/// `POST /sentiment/book/<id>` (`queue_book_tone`): score one book (a hidden task).
pub async fn book_handler(
    State(state): State<Arc<AppState>>,
    UrlPath(book_id): UrlPath<String>,
    request: Request,
) -> Response {
    // Flask's `<int:book_id>`: ASCII digits only.
    match book_id.parse::<i64>() {
        Ok(id) if book_id.bytes().all(|byte| byte.is_ascii_digit()) => {
            queue(
                state,
                request,
                Some(id),
                "Sentence tone queued for this book",
            )
            .await
        }
        _ => json_response(
            StatusCode::NOT_FOUND,
            json!({"success": false, "message": "Not found"}),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobs::{Queue, Stat};
    use std::time::Duration;

    #[test]
    fn missing_results_precede_stale_and_current_tone() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("tone.json");
        std::fs::write(
            &path,
            json!({
                "version": taratsa_text::constants::SENTENCE_TONE_VERSION,
                "books": {"60": {"mean": 0.2}, "30": {"mean": 0.1}, "50": {}, "20": {}}
            })
            .to_string(),
        )
        .unwrap();
        let previous = crate::analysis_job::result_ids(&path, "books");
        let current = stored_book_ids(&path);
        let mut ids = [10, 20, 30, 40, 50, 60];
        crate::analysis_job::prioritize(&mut ids, |id| {
            (tone_priority(*id, &previous, &current), *id)
        });
        assert_eq!(ids, [40, 10, 50, 20, 60, 30]);
        std::fs::write(&path, r#"{"version":0,"books":{"60":{"mean":0.2}}}"#).unwrap();
        let previous = crate::analysis_job::result_ids(&path, "books");
        let current = stored_book_ids(&path);
        assert_eq!(tone_priority(60, &previous, &current), 1);
        assert_eq!(tone_priority(10, &previous, &current), 0);
    }

    /// Without the model files the task fails with Python's message instead of scoring anything.
    #[tokio::test]
    async fn missing_models_fail_the_task() {
        let queue = Queue::start();
        let directory = std::env::temp_dir().join("tone-job-no-models");
        queue.add(
            Some("adminzxc"),
            SentenceTone::new(
                directory.join("metadata.db"),
                directory.clone(),
                directory.join("ocr-cache").join("results"),
                directory.join("sentiment_model"),
                None,
            ),
            false,
        );
        for _ in 0..200 {
            if let Some(task) = queue.tasks().first()
                && task.stat == Stat::Fail
            {
                assert_eq!(task.name, "Sentence tone");
                assert!(
                    task.error
                        .as_deref()
                        .is_some_and(|error| error.starts_with("sentiment models not found in "))
                );
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("task did not fail: {:?}", queue.tasks());
    }

    #[test]
    fn model_root_sits_beside_the_static_directory() {
        if std::env::var_os("SENTIMENT_MODEL_ROOT").is_none() {
            assert_eq!(
                model_root(Path::new("/app/calibre-web/assets/static")),
                PathBuf::from("/app/calibre-web/assets/sentiment_model")
            );
        }
    }
}
