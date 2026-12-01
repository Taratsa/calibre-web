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
    analysis_directory, authorize, cached_markup, json_response, load_entries,
};
use crate::jobs::{Ctx, Job};
use axum::extract::{Path as UrlPath, Request, State};
use axum::http::StatusCode;
use axum::response::Response;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use taratsa_text::tone::Scorer;
use taratsa_text::{classifier, data, emotions};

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
pub struct SentenceTone {
    pub metadata_db: PathBuf,
    pub book_path: PathBuf,
    pub cache_directory: PathBuf,
    pub model_root: PathBuf,
    pub book_ids: Option<Vec<i64>>,
}

impl SentenceTone {
    /// `score_books`: returns how many books got a tone; writes the stored file.
    fn score(&self, ctx: &Ctx) -> Result<usize, String> {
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
        let entries = load_entries(&self.metadata_db, self.book_ids.as_deref(), false)?;
        let total = entries.len();
        let store = analysis_directory(&self.cache_directory)?.join("sentiment_sentences.json");
        let mut scorer = Scorer::new(store, data::language_words());
        for (index, entry) in entries.iter().enumerate() {
            if let Some(markup) = cached_markup(&self.book_path, &self.cache_directory, entry) {
                scorer.add(entry.id, &markup, &entry.languages)?;
            }
            // The store is only rewritten every 200 books, so this is the first sign of movement.
            let done = index + 1;
            ctx.progress(done as f64 / total as f64);
            ctx.message(format!("Scoring sentence tone: {done} of {total} books"));
        }
        scorer.finish()
    }
}

impl Job for SentenceTone {
    fn name(&self) -> String {
        "Sentence tone".to_owned()
    }

    fn run(self: Box<Self>, ctx: &Ctx) -> Result<(), String> {
        ctx.message("Scoring sentence tone");
        let books = self.score(ctx)?;
        ctx.progress(1.0);
        ctx.message(format!("Sentence tone complete: {books} books"));
        Ok(())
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
    let job = SentenceTone {
        metadata_db: settings.metadata_db(),
        book_path: settings.book_path().to_owned(),
        cache_directory: state.ocr_cache_directory.clone(),
        model_root: model_root(&state.static_directory),
        book_ids: book_id.map(|id| vec![id]),
    };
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

    /// Without the model files the task fails with Python's message instead of scoring anything.
    #[tokio::test]
    async fn missing_models_fail_the_task() {
        let queue = Queue::start();
        let directory = std::env::temp_dir().join("tone-job-no-models");
        queue.add(
            Some("adminzxc"),
            SentenceTone {
                metadata_db: directory.join("metadata.db"),
                book_path: directory.clone(),
                cache_directory: directory.join("ocr-cache").join("results"),
                model_root: directory.join("sentiment_model"),
                book_ids: None,
            },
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
