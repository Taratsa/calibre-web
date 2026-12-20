//! Explicit, resumable entity extraction for the Rust queue: `POST /entities/run` and the job behind it.
//!
//! This is deliberately separate from the corpus rebuild. NER is far slower than token counting (the whole text of a
//! book goes through the model, at about 700 sentences/s on the remote GPU service), so running it inside `analysis_job` would make every OCR-triggered corpus rebuild
//! take a day and would bump `ANALYSIS_VERSION`, hiding the existing corpus until it finished. Instead this job writes
//! its own store, `<OCR_CACHE_DIR>/../analysis/entities.json`:
//!
//! `{"version": ENTITY_VERSION, "built_at": "...", "books": {id: {person: [[name,count],...], location: [...],
//! organization: [...]}}}`
//!
//! The corpus files and `ANALYSIS_VERSION` are untouched. The job skips books already recorded at `ENTITY_VERSION`, so a
//! paused job, a cancelled-then-restarted job, or a re-triggered job after a process restart continues where the store
//! left off. It writes a checkpoint every `ENTITY_WRITE_EVERY` books and on pause/cancel. Models come from
//! `<NER_MODEL_ROOT>/onnx/model_quantized.onnx`, `tokenizer.json` and `config.json`; the Docker image ships them and
//! sets `NER_MODEL_ROOT`. A missing model fails this explicit job; it never changes the corpus output.

use crate::AppState;
use crate::analysis_job::{
    Entry, analysis_directory, authorize, cached_markup, json_response, load_entries,
    write_atomically,
};
use crate::entity_stats;
use crate::jobs::{Ctx, Job, JobResult};
use axum::extract::{Path as UrlPath, Request, State};
use axum::http::StatusCode;
use axum::response::Response;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::ErrorKind;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use taratsa_text::constants::{ENTITY_VERSION, ENTITY_WRITE_EVERY};
use taratsa_text::entities::{self, Counts};
use taratsa_text::tone::timestamp_now;

const STORE_FILE: &str = "entities.json";

/// Where the NER model lives: `NER_MODEL_ROOT`, else `ner/` below the sentence-tone model root.
pub fn model_root(assets_directory: &Path) -> PathBuf {
    std::env::var_os("NER_MODEL_ROOT")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| crate::tone_job::model_root(assets_directory).join("ner"))
}

/// The separate entity store. It is rewritten as a whole at checkpoints, so a reader never sees half a file.
struct Store {
    path: PathBuf,
    books: Map<String, Value>,
    /// Cache-key-independent fingerprint of the OCR markup each book's entities were derived from.
    sources: Map<String, Value>,
    dirty: usize,
}

impl Store {
    fn load(path: PathBuf) -> Result<Self, String> {
        let mut books = Map::new();
        let mut sources = Map::new();
        match fs::read_to_string(&path) {
            Ok(text) => {
                let payload: Value = serde_json::from_str(&text)
                    .map_err(|error| format!("{}: {error}", path.display()))?;
                // A store of another version describes a different model/sample rule; ignore it and start over.
                if payload.get("version").and_then(Value::as_u64) == Some(u64::from(ENTITY_VERSION))
                {
                    books = payload
                        .get("books")
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_default();
                    sources = payload
                        .get("sources")
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_default();
                }
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(format!("{}: {error}", path.display())),
        }
        Ok(Self {
            path,
            books,
            sources,
            dirty: 0,
        })
    }

    /// A stored record is reusable only when the OCR text it came from is byte-identical.
    fn fresh(&self, book_id: i64, fingerprint: &str) -> bool {
        let key = book_id.to_string();
        self.books.contains_key(&key)
            && self.sources.get(&key).and_then(Value::as_str) == Some(fingerprint)
    }

    fn priority(
        &self,
        book_id: i64,
        previous: &std::collections::HashSet<i64>,
        fingerprint: Option<&str>,
    ) -> u8 {
        if !previous.contains(&book_id) {
            0
        } else if fingerprint.is_some_and(|value| self.fresh(book_id, value)) {
            2
        } else {
            1
        }
    }

    fn insert(&mut self, book_id: i64, counts: &Counts, fingerprint: String) {
        let key = book_id.to_string();
        self.books.insert(key.clone(), counts_json(counts));
        self.sources.insert(key, Value::String(fingerprint));
        self.dirty += 1;
    }

    fn checkpoint(&mut self) -> Result<(), String> {
        if self.dirty == 0 {
            return Ok(());
        }
        let directory = self
            .path
            .parent()
            .ok_or_else(|| format!("{} has no parent directory", self.path.display()))?;
        let payload = json!({
            "version": ENTITY_VERSION,
            "built_at": timestamp_now(),
            "books": &self.books,
            "sources": &self.sources,
        });
        write_atomically(directory, STORE_FILE, &payload.to_string())?;
        self.dirty = 0;
        Ok(())
    }

    fn len(&self) -> usize {
        self.books.len()
    }
}

fn entity_rows(rows: &[(String, u32)]) -> Vec<Value> {
    rows.iter()
        .map(|(name, count)| json!([name, count]))
        .collect()
}

fn counts_json(counts: &Counts) -> Value {
    json!({
        "person": entity_rows(&counts.person),
        "location": entity_rows(&counts.location),
        "organization": entity_rows(&counts.organization),
        "event": entity_rows(&counts.event),
        "law": entity_rows(&counts.law),
        "year": entity_rows(&counts.year),
    })
}

/// Fingerprint of the OCR markup a record was derived from. A cache-key replacement or re-OCR changes the bytes,
/// so the next entity run reprocesses the book instead of keeping a stale record forever.
fn source_fingerprint(markup: &str) -> String {
    hex::encode(Sha256::digest(markup.as_bytes()))
}

/// The service refuses more than 256 sentences or 1 MB per request (`ner_http.rs`); a book is cut into requests of at
/// most this many sentences and [`REQUEST_BYTES`] of text.
const REQUEST_SENTENCES: usize = 256;
const REQUEST_BYTES: usize = 900_000;
/// Requests in flight. Measured against the GPU service: 1 request 264 sentences/s, 4 701, 8 772, 12 775.
const REQUEST_WORKERS: usize = 8;
/// A batch of books is gathered until it holds this many books or sentences, then sent together.
const WINDOW_BOOKS: usize = 16;
const WINDOW_SENTENCES: usize = 4096;

/// The index ranges of `sentences` that go into one request each, in order.
fn chunk_ranges(sentences: &[String]) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    let (mut start, mut bytes) = (0usize, 0usize);
    for (index, sentence) in sentences.iter().enumerate() {
        if index > start
            && (index - start == REQUEST_SENTENCES || bytes + sentence.len() > REQUEST_BYTES)
        {
            ranges.push(start..index);
            start = index;
            bytes = 0;
        }
        bytes += sentence.len();
    }
    if start < sentences.len() {
        ranges.push(start..sentences.len());
    }
    ranges
}

/// HTTP client for the remote NER service (`NER_URL`, `POST /v1/ner`). The service returns raw model spans; the
/// gazetteer and the aggregation stay here, so the service can run any model with the same contract.
pub struct Remote {
    base: String,
    client: reqwest::blocking::Client,
}

impl Remote {
    /// `NER_URL` when set (e.g. `http://ner:8085`). Absent means in-process inference.
    pub fn from_env() -> Option<Self> {
        let base = std::env::var("NER_URL").ok()?;
        let base = base.trim().trim_end_matches('/').to_owned();
        if base.is_empty() {
            return None;
        }
        let client = reqwest::blocking::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(5))
            .timeout(std::time::Duration::from_secs(300))
            .build()
            .ok()?;
        Some(Self { base, client })
    }

    /// A client for an explicit base URL (tests; production goes through `from_env`).
    #[cfg(test)]
    fn at(base: String) -> Self {
        Self {
            base,
            client: reqwest::blocking::Client::builder()
                .timeout(std::time::Duration::from_secs(30))
                .build()
                .expect("client"),
        }
    }

    /// Spans for `sentences` in the request order.
    pub fn spans(&self, sentences: &[String]) -> Result<Vec<Vec<entities::Mention>>, String> {
        self.spans_many(&[sentences], &mut Vec::new())
            .pop()
            .unwrap_or_else(|| Ok(Vec::new()))
    }

    /// Spans for every sentence of several books, one result per book. Each book is cut into requests the service
    /// accepts ([`chunk_ranges`]) and all requests of the batch are sent by [`REQUEST_WORKERS`] threads, so a long book
    /// keeps the GPU busy and a run of short books is not paid for one round trip at a time. A failed request fails
    /// its book (and stops new requests); the books before it in the batch keep their results.
    pub fn spans_many(
        &self,
        books: &[&[String]],
        timing: &mut Vec<(u64, i64)>,
    ) -> Vec<Result<Vec<Vec<entities::Mention>>, String>> {
        type Rows = Vec<Vec<entities::Mention>>;
        let tasks: Vec<(usize, Range<usize>)> = books
            .iter()
            .enumerate()
            .flat_map(|(book, sentences)| {
                chunk_ranges(sentences)
                    .into_iter()
                    .map(move |range| (book, range))
            })
            .collect();
        let next = AtomicUsize::new(0);
        let failed = AtomicBool::new(false);
        let done: Mutex<Vec<Option<Result<Rows, String>>>> =
            Mutex::new((0..tasks.len()).map(|_| None).collect());
        // Per book: requests sent and the span from the first request's start to the last answer (the statistic
        // `entity_stats` records). The span covers the remote queue and the network, not GPU time.
        let starts: Mutex<Vec<Option<Instant>>> = Mutex::new(vec![None; books.len()]);
        let sent: Mutex<Vec<u64>> = Mutex::new(vec![0; books.len()]);
        let finished: Mutex<Vec<Option<Instant>>> = Mutex::new(vec![None; books.len()]);
        std::thread::scope(|scope| {
            for _ in 0..REQUEST_WORKERS.min(tasks.len()) {
                scope.spawn(|| {
                    loop {
                        let at = next.fetch_add(1, Ordering::SeqCst);
                        if at >= tasks.len() || failed.load(Ordering::SeqCst) {
                            break;
                        }
                        let (book, range) = &tasks[at];
                        starts
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)[*book]
                            .get_or_insert_with(Instant::now);
                        sent.lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)[*book] += 1;
                        let outcome = self.request(&books[*book][range.clone()]);
                        finished
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)[*book] =
                            Some(Instant::now());
                        if outcome.is_err() {
                            failed.store(true, Ordering::SeqCst);
                        }
                        done.lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)[at] = Some(outcome);
                    }
                });
            }
        });
        let starts = starts
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let sent = sent
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let finished = finished
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *timing = books
            .iter()
            .enumerate()
            .map(|(book, _)| {
                let span = match (starts[book], finished[book]) {
                    (Some(start), Some(end)) => end.saturating_duration_since(start),
                    _ => Duration::ZERO,
                };
                (sent[book], span.as_millis() as i64)
            })
            .collect();
        let done = done
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut results: Vec<Result<Rows, String>> = books.iter().map(|_| Ok(Vec::new())).collect();
        for ((book, _), outcome) in tasks.iter().zip(done) {
            let outcome =
                outcome.unwrap_or_else(|| Err("not sent after an earlier failure".to_owned()));
            match (&mut results[*book], outcome) {
                (Ok(all), Ok(rows)) => all.extend(rows),
                (slot @ Ok(_), Err(error)) => *slot = Err(error),
                (Err(_), _) => {}
            }
        }
        results
    }

    /// One `POST /v1/ner` for at most [`REQUEST_SENTENCES`] sentences.
    fn request(&self, sentences: &[String]) -> Result<Vec<Vec<entities::Mention>>, String> {
        if sentences.is_empty() {
            return Ok(Vec::new());
        }
        let response = self
            .client
            .post(format!("{}/v1/ner", self.base))
            .json(&json!({ "sentences": sentences }))
            .send()
            .map_err(|error| format!("{}: {error}", self.base))?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().unwrap_or_default();
            return Err(format!(
                "{}: HTTP {status}: {}",
                self.base,
                body.trim().chars().take(200).collect::<String>()
            ));
        }
        let payload: Value = response
            .json()
            .map_err(|error| format!("{}: bad JSON: {error}", self.base))?;
        let rows = payload
            .get("mentions")
            .and_then(Value::as_array)
            .ok_or_else(|| format!("{}: no mentions array", self.base))?;
        if rows.len() != sentences.len() {
            return Err(format!(
                "{}: {} mention rows for {} sentences",
                self.base,
                rows.len(),
                sentences.len()
            ));
        }
        rows.iter()
            .map(|row| {
                row.as_array()
                    .ok_or_else(|| "mention row is not an array".to_owned())?
                    .iter()
                    .map(|mention| {
                        let start = mention
                            .get("start")
                            .and_then(Value::as_u64)
                            .ok_or_else(|| "mention without start".to_owned())?
                            as usize;
                        let end = mention
                            .get("end")
                            .and_then(Value::as_u64)
                            .ok_or_else(|| "mention without end".to_owned())?
                            as usize;
                        let category = mention
                            .get("category")
                            .and_then(Value::as_str)
                            .and_then(entities::Category::parse)
                            .ok_or_else(|| "mention with an unknown category".to_owned())?;
                        Ok(entities::Mention {
                            category,
                            start,
                            end,
                        })
                    })
                    .collect()
            })
            .collect()
    }
}

/// How one stretch of work ended.
enum Step {
    Done(usize),
    Paused,
    Stopped,
}

/// `TaskEntityExtraction`: extract entity mentions for every book with cached text.
pub struct EntityExtraction {
    pub metadata_db: PathBuf,
    pub book_path: PathBuf,
    pub cache_directory: PathBuf,
    pub model_root: PathBuf,
    pub book_ids: Option<Vec<i64>>,
    /// `NER_URL` service; `None` runs the model in this process.
    remote: Option<Remote>,
    /// The books of this run, read when it first starts; kept across a pause so the run is one pass over one list.
    entries: Option<Vec<Entry>>,
    /// Index of the first book not yet handled.
    next: usize,
}

impl EntityExtraction {
    pub fn new(
        metadata_db: PathBuf,
        book_path: PathBuf,
        cache_directory: PathBuf,
        model_root: PathBuf,
        book_ids: Option<Vec<i64>>,
    ) -> Self {
        Self::with_remote(
            metadata_db,
            book_path,
            cache_directory,
            model_root,
            book_ids,
            Remote::from_env(),
        )
    }

    pub fn with_remote(
        metadata_db: PathBuf,
        book_path: PathBuf,
        cache_directory: PathBuf,
        model_root: PathBuf,
        book_ids: Option<Vec<i64>>,
        remote: Option<Remote>,
    ) -> Self {
        Self {
            metadata_db,
            book_path,
            cache_directory,
            model_root,
            book_ids,
            remote,
            entries: None,
            next: 0,
        }
    }

    /// Extract from the current position until the end, a pause or a cancel. Checkpoints are what make a resume
    /// cheap; the store also lets a freshly queued job skip everything an earlier run finished.
    fn step(&mut self, ctx: &Ctx) -> Result<Step, String> {
        if self.remote.is_none() {
            if !entities::available(&self.model_root) {
                return Err(format!(
                    "entity model not found in {} and NER_URL is unset (set one of them)",
                    self.model_root.display()
                ));
            }
            entities::configure(&self.model_root.to_string_lossy());
        }
        let store_path = analysis_directory(&self.cache_directory)?.join(STORE_FILE);
        let mut store = Store::load(store_path.clone())?;
        if self.entries.is_none() {
            let previous = crate::analysis_job::result_ids(&store_path, "books");
            let mut entries = load_entries(&self.metadata_db, self.book_ids.as_deref(), false)?;
            crate::analysis_job::prioritize(&mut entries, |entry| {
                let fingerprint = previous
                    .contains(&entry.id)
                    .then(|| {
                        cached_markup(&self.book_path, &self.cache_directory, entry)
                            .map(|markup| source_fingerprint(&markup))
                    })
                    .flatten();
                let priority = store.priority(entry.id, &previous, fingerprint.as_deref());
                (priority, entry.id)
            });
            self.entries = Some(entries);
        }
        let total = self.entries.as_ref().map_or(0, Vec::len);
        let skip_stored = self.book_ids.is_none();
        while self.next < total {
            if ctx.cancelled() {
                store.checkpoint()?;
                ctx.message(format!(
                    "Entity extraction stopped at {} of {total} books",
                    self.next
                ));
                return Ok(Step::Stopped);
            }
            if ctx.pause_requested() {
                store.checkpoint()?;
                ctx.message(format!("Paused at {} of {total} books", self.next));
                return Ok(Step::Paused);
            }
            // Gather the next books that need work. Books already stored for this exact text are passed over.
            let mut window: Vec<(usize, i64, String, Vec<String>)> = Vec::new();
            let mut queued = 0usize;
            let mut scanned = self.next;
            while scanned < total && window.len() < WINDOW_BOOKS && queued < WINDOW_SENTENCES {
                let entry = &self.entries.as_ref().expect("entries loaded")[scanned];
                if let Some(markup) = cached_markup(&self.book_path, &self.cache_directory, entry) {
                    let fingerprint = source_fingerprint(&markup);
                    if !(skip_stored && store.fresh(entry.id, &fingerprint)) {
                        let sentences = entities::book_sentences(&markup);
                        queued += sentences.len();
                        window.push((scanned, entry.id, fingerprint, sentences));
                    }
                }
                scanned += 1;
            }
            let results = match &self.remote {
                Some(remote) => {
                    let books: Vec<&[String]> =
                        window.iter().map(|book| book.3.as_slice()).collect();
                    let mut timing = Vec::new();
                    let results = remote.spans_many(&books, &mut timing);
                    Some((results, timing))
                }
                None => Some((
                    window.iter().map(|book| entities::spans(&book.3)).collect(),
                    Vec::new(),
                )),
            };
            let (results, timing) = results.expect("results gathered above");
            for (at, ((index, id, fingerprint, sentences), result)) in
                window.iter().zip(results).enumerate()
            {
                let (requests, wall_ms) = timing.get(at).copied().unwrap_or((0, 0));
                let attempt = |outcome: entity_stats::Outcome, reason: Option<String>| {
                    entity_stats::record(
                        &self.cache_directory,
                        &entity_stats::Attempt {
                            at: timestamp_now(),
                            book: *id,
                            version: ENTITY_VERSION,
                            outcome,
                            sentences: sentences.len() as u64,
                            chars: sentences.iter().map(|s| s.len() as u64).sum(),
                            requests,
                            wall_ms,
                            reason,
                        },
                    );
                };
                match result {
                    Ok(mentions) => {
                        store.insert(
                            *id,
                            &entities::summarize(sentences, &mentions),
                            fingerprint.clone(),
                        );
                        attempt(entity_stats::Outcome::Done, None);
                    }
                    Err(error) => {
                        attempt(
                            entity_stats::Outcome::Failed,
                            Some(error.chars().take(120).collect()),
                        );
                        // Keep every book finished before the failing one; a retry resumes from here.
                        store.checkpoint()?;
                        self.next = *index;
                        return Err(format!("entities for book {id}: {error}"));
                    }
                }
            }
            if store.dirty >= ENTITY_WRITE_EVERY {
                store.checkpoint()?;
            }
            self.next = scanned;
            ctx.progress(self.next as f64 / total.max(1) as f64);
            ctx.message(format!(
                "Extracting entity mentions: {} of {total} books",
                self.next
            ));
        }
        store.checkpoint()?;
        Ok(Step::Done(store.len()))
    }
}

impl Job for EntityExtraction {
    fn name(&self) -> String {
        "Entity extraction".to_owned()
    }

    fn parallel_safe(&self) -> bool {
        true
    }

    fn cancellable(&self) -> bool {
        true
    }

    fn pausable(&self) -> bool {
        true
    }

    fn run(self: Box<Self>, ctx: &Ctx) -> Result<(), String> {
        match self.run_resumable(ctx) {
            JobResult::Completed(result) => result,
            JobResult::Paused(_) => Err("paused outside the queue".to_owned()),
        }
    }

    fn run_resumable(mut self: Box<Self>, ctx: &Ctx) -> JobResult {
        ctx.message("Extracting entity mentions");
        match self.step(ctx) {
            Ok(Step::Done(books)) => {
                ctx.progress(1.0);
                ctx.message(format!("Entity extraction complete: {books} books stored"));
                JobResult::Completed(Ok(()))
            }
            Ok(Step::Stopped) => JobResult::Completed(Ok(())),
            Ok(Step::Paused) => JobResult::Paused(self),
            Err(error) => JobResult::Completed(Err(error)),
        }
    }
}

/// Queue a run over the whole library (`book_ids` None) or over explicitly listed books. An explicit list is
/// reprocessed even when the store already holds the book, so a manual run is a refresh, not a no-op.
async fn queue(
    state: Arc<AppState>,
    request: Request,
    book_ids: Option<Vec<i64>>,
    message: &str,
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
            json!({"success": false, "message": "Entity extraction does not support Google Drive libraries"}),
        );
    }
    let hidden = book_ids.is_some();
    let job = EntityExtraction::new(
        settings.metadata_db(),
        settings.book_path().to_owned(),
        state.ocr_cache_directory.clone(),
        model_root(&state.assets_directory),
        book_ids,
    );
    // A per-book run is hidden: it is listed while it waits and runs and then forgotten, like the per-book tone task.
    let task_id = state.queue().add(Some(&admin.name), job, hidden);
    json_response(
        StatusCode::OK,
        json!({
            "success": true,
            "message": message,
            "task_id": task_id.to_string(),
        }),
    )
}

/// `POST /entities/run`: queue the explicit entity job for the whole library.
pub async fn run_handler(State(state): State<Arc<AppState>>, request: Request) -> Response {
    queue(state, request, None, "Entity extraction queued").await
}

/// `POST /entities/book/<id>`: extract entity mentions for one book again (a hidden task).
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
                Some(vec![id]),
                "Entity extraction queued for this book",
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

    #[test]
    fn missing_results_precede_stale_and_current_entities() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(STORE_FILE);
        let mut store = Store::load(path.clone()).unwrap();
        for id in [60, 50, 30, 20] {
            store.insert(
                id,
                &counts(),
                if [60, 30].contains(&id) {
                    "same"
                } else {
                    "old"
                }
                .into(),
            );
        }
        store.checkpoint().unwrap();
        let previous = crate::analysis_job::result_ids(&path, "books");
        let mut ids = [10, 20, 30, 40, 50, 60];
        crate::analysis_job::prioritize(&mut ids, |id| {
            (store.priority(*id, &previous, Some("same")), *id)
        });
        assert_eq!(ids, [40, 10, 50, 20, 60, 30]);
        fs::write(&path, r#"{"version":0,"books":{"60":{}}}"#).unwrap();
        let previous = crate::analysis_job::result_ids(&path, "books");
        let store = Store::load(path).unwrap();
        assert_eq!(store.priority(60, &previous, Some("same")), 1);
        assert_eq!(store.priority(10, &previous, Some("same")), 0);
    }

    fn counts() -> Counts {
        Counts {
            person: vec![("Soekarno".to_string(), 3)],
            location: vec![("Jakarta".to_string(), 2)],
            organization: Vec::new(),
            event: vec![("Pemilu 2024".to_string(), 2)],
            law: vec![("UUD 1945".to_string(), 4)],
            year: vec![("1965".to_string(), 9)],
        }
    }

    #[test]
    fn store_round_trips_the_frontend_shape_and_skips_finished_books() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(STORE_FILE);
        let mut store = Store::load(path.clone()).unwrap();
        assert_eq!(store.len(), 0);
        store.insert(7, &counts(), "source-a".to_string());
        store.checkpoint().unwrap();

        let loaded = Store::load(path).unwrap();
        assert!(loaded.fresh(7, "source-a"));
        assert!(!loaded.fresh(7, "source-b"), "changed OCR must reprocess");
        assert!(!loaded.fresh(8, "source-a"));
        assert_eq!(loaded.len(), 1);

        let text = fs::read_to_string(directory.path().join(STORE_FILE)).unwrap();
        assert!(
            text.contains(&format!("\"version\":{ENTITY_VERSION}")),
            "{text}"
        );
        assert!(text.contains("\"person\":[[\"Soekarno\",3]]"), "{text}");
        assert!(text.contains("\"organization\":[]"), "{text}");
        assert!(text.contains("\"event\":[[\"Pemilu 2024\",2]]"), "{text}");
        assert!(text.contains("\"law\":[[\"UUD 1945\",4]]"), "{text}");
        assert!(text.contains("\"year\":[[\"1965\",9]]"), "{text}");
        assert!(text.contains("\"sources\":{\"7\":\"source-a\"}"), "{text}");
    }

    #[test]
    fn a_store_of_another_version_is_not_reused() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(STORE_FILE);
        fs::write(
            &path,
            "{\"version\":999,\"built_at\":\"t\",\"books\":{\"7\":{\"person\":[]}}}",
        )
        .unwrap();
        let store = Store::load(path).unwrap();
        assert!(!store.fresh(7, "source-a"));
    }
}

#[cfg(test)]
mod remote_tests {
    use super::*;
    use std::io::{Read, Write};

    fn serve(body: &'static str) -> (std::thread::JoinHandle<()>, String) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut request = [0u8; 4096];
            let _ = socket.read(&mut request);
            write!(
                socket,
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(),
                body
            )
            .unwrap();
        });
        (server, format!("http://{address}"))
    }

    #[test]
    fn the_remote_client_parses_the_service_contract() {
        let body = concat!(
            r#"{"mentions":[[{"start":0,"end":8,"category":"person"},"#,
            r#"{"start":13,"end":18,"category":"location"}]]}"#
        );
        let (server, base) = serve(body);
        let spans = Remote::at(base)
            .spans(&["Soekarno dari Jakarta".to_string()])
            .unwrap();
        server.join().unwrap();
        assert_eq!(
            spans,
            vec![vec![
                entities::Mention {
                    category: entities::Category::Person,
                    start: 0,
                    end: 8
                },
                entities::Mention {
                    category: entities::Category::Location,
                    start: 13,
                    end: 18
                },
            ]]
        );
    }

    #[test]
    fn a_service_that_only_knows_the_three_original_categories_is_accepted() {
        // Backward compatibility: a NER service built before `event`/`law`/`date` existed sends only these three
        // categories, and the job then simply finds no event, law or year.
        let body = r#"{"mentions":[[{"start":0,"end":8,"category":"person"},{"start":13,"end":17,"category":"organization"},{"start":22,"end":30,"category":"location"}]]}"#;
        let (server, base) = serve(body);
        let spans = Remote::at(base)
            .spans(&["Soekarno dari PKI di Jakarta".to_string()])
            .unwrap();
        server.join().unwrap();
        let categories: Vec<_> = spans[0].iter().map(|mention| mention.category).collect();
        assert_eq!(
            categories,
            vec![
                entities::Category::Person,
                entities::Category::Organization,
                entities::Category::Location
            ]
        );
    }

    #[test]
    fn an_unknown_category_is_refused_rather_than_silently_dropped() {
        // The other direction is NOT compatible: an app build that predates `event`/`law`/`date` rejects a newer
        // service's spans, so rolling the app back while the remote service stays new breaks entity runs.
        let body = r#"{"mentions":[[{"start":0,"end":4,"category":"quantity"}]]}"#;
        let (server, base) = serve(body);
        let error = Remote::at(base).spans(&["1000".to_string()]).unwrap_err();
        server.join().unwrap();
        assert!(error.contains("unknown category"), "{error}");
    }

    #[test]
    fn a_row_count_mismatch_is_an_error() {
        let (server, base) = serve(r#"{"mentions":[]}"#);
        let error = Remote::at(base)
            .spans(&["Soekarno".to_string()])
            .unwrap_err();
        server.join().unwrap();
        assert!(error.contains("mention rows"), "{error}");
    }

    /// A service that answers every connection (one thread each) with one empty mention row per sentence, records the
    /// size of each request and fails the request whose first sentence is "boom".
    fn serve_counting() -> (String, Arc<Mutex<Vec<usize>>>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let sizes: Arc<Mutex<Vec<usize>>> = Arc::new(Mutex::new(Vec::new()));
        let seen = sizes.clone();
        std::thread::spawn(move || {
            for socket in listener.incoming() {
                let mut socket = socket.unwrap();
                let seen = seen.clone();
                std::thread::spawn(move || {
                    let mut data = Vec::new();
                    let mut chunk = [0u8; 8192];
                    let (head_end, length) = loop {
                        let n = socket.read(&mut chunk).unwrap();
                        data.extend_from_slice(&chunk[..n]);
                        if let Some(at) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                            let head = String::from_utf8_lossy(&data[..at]).to_ascii_lowercase();
                            let length = head
                                .lines()
                                .find_map(|line| line.strip_prefix("content-length: "))
                                .and_then(|value| value.trim().parse::<usize>().ok())
                                .unwrap();
                            break (at + 4, length);
                        }
                    };
                    while data.len() < head_end + length {
                        let n = socket.read(&mut chunk).unwrap();
                        data.extend_from_slice(&chunk[..n]);
                    }
                    let request: Value = serde_json::from_slice(&data[head_end..]).unwrap();
                    let sentences = request["sentences"].as_array().unwrap();
                    seen.lock().unwrap().push(sentences.len());
                    let (status, body) = if sentences[0] == "boom" {
                        ("500 Internal Server Error", "{}".to_owned())
                    } else {
                        let rows = vec![
                            json!([{"start": 0, "end": 3, "category": "person"}]);
                            sentences.len()
                        ];
                        ("200 OK", json!({"mentions": rows}).to_string())
                    };
                    write!(
                        socket,
                        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .unwrap();
                });
            }
        });
        (format!("http://{address}"), sizes)
    }

    fn sentences(count: usize) -> Vec<String> {
        (0..count)
            .map(|index| format!("Soekarno {index}"))
            .collect()
    }

    #[test]
    fn a_long_book_is_cut_into_requests_the_service_accepts_and_every_sentence_comes_back() {
        let (base, sizes) = serve_counting();
        let book = sentences(600);
        let books: Vec<&[String]> = vec![&book];
        let mut timing = Vec::new();
        let mut results = Remote::at(base).spans_many(&books, &mut timing);
        let rows = results.remove(0).unwrap();
        assert_eq!(
            rows.len(),
            600,
            "one row per sentence, none dropped or repeated"
        );
        let mut sizes = sizes.lock().unwrap().clone();
        sizes.sort_unstable();
        assert_eq!(
            sizes,
            vec![88, 256, 256],
            "600 sentences in 256-sentence requests"
        );
    }

    #[test]
    fn books_in_one_batch_keep_their_own_rows_and_one_failing_book_spares_the_earlier_ones() {
        let (base, _) = serve_counting();
        let (first, second, third) = (sentences(3), vec!["boom".to_owned()], sentences(2));
        let books: Vec<&[String]> = vec![&first, &second, &third];
        let mut timing = Vec::new();
        let mut results = Remote::at(base).spans_many(&books, &mut timing);
        assert_eq!(results.len(), 3);
        assert_eq!(results.remove(0).unwrap().len(), 3);
        assert!(results.remove(0).unwrap_err().contains("HTTP 500"));
        // The third book is after the failure: it either finished or was not sent, never silently wrong.
        match results.remove(0) {
            Ok(rows) => assert_eq!(rows.len(), 2),
            Err(error) => assert!(
                error.contains("not sent") || error.contains("HTTP"),
                "{error}"
            ),
        }
    }

    #[test]
    fn chunk_ranges_respect_the_sentence_and_byte_limits() {
        assert!(chunk_ranges(&[]).is_empty());
        assert_eq!(chunk_ranges(&sentences(256)), vec![0..256]);
        assert_eq!(chunk_ranges(&sentences(257)), vec![0..256, 256..257]);
        let heavy: Vec<String> = (0..5).map(|_| "x".repeat(400_000)).collect();
        let ranges = chunk_ranges(&heavy);
        assert_eq!(ranges, vec![0..2, 2..4, 4..5], "900 kB per request at most");
        for range in chunk_ranges(&sentences(1000)) {
            assert!(range.len() <= REQUEST_SENTENCES);
        }
    }
}
