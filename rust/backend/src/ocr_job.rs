//! OCR jobs: the reader-triggered queue (`cps/tasks/ocr_queue.py`) and the admin/scheduled scan
//! (`cps/tasks/ocr_scan.py`), both on top of `ocr_extract`.
//!
//! - **Reader queue**: one in-memory single-worker queue, separate from the shared job queue (a PDF can take minutes and
//!   must not block cover thumbnails or the metadata backup). At most [`MAX_PENDING_JOBS`] jobs are queued or running; a
//!   failed job stays visible to the reader page for [`FAILED_VISIBLE_SECONDS`] and may be queued again at once. The
//!   queue lives in memory: a restart drops queued jobs, finished results are on disk.
//! - **Scan**: [`OcrScan`] is a [`Job`] for the shared queue. A full scan (no book ids) ends by calling the hook set with
//!   [`set_full_scan_hook`] (the corpus rebuild lives in another module), exactly where Python called `rebuild_corpus`.
//!   `POST /ocr/scan` is [`scan_handler`].

use crate::AppState;
use crate::admin::require_admin;
use crate::jobs::{Ctx, Job};
use crate::ocr_extract::{self, Book, Config, OcrError};
use crate::twofa::{csrf_ok, now, parse_form};
use axum::body::Bytes;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use rusqlite::{Connection, OpenFlags};
use serde_json::json;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

/// A crawler or a stampede must not be able to queue GPU work for the whole catalog.
pub const MAX_PENDING_JOBS: usize = 5;
/// How long a failed job stays visible to the reader page before it is forgotten.
pub const FAILED_VISIBLE_SECONDS: u64 = 600;
/// A scan stops after this many TurboOCR requests in a row that got no answer at all.
pub const MAX_UNREACHABLE_RUN: usize = 3;

// ------------------------------------------------------------------------------------------------ reader queue

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Status {
    Queued,
    Processing,
    Failed,
    Done,
}

impl Status {
    const fn name(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Processing => "processing",
            Self::Failed => "failed",
            Self::Done => "done",
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Record {
    status: Status,
    pages_done: u64,
    pages_total: u64,
    finished_at: Option<Instant>,
    /// Set on a failed job whose TurboOCR request got no answer, so the reader page can say the server is down.
    server_unreachable: bool,
}

type Key = (i64, String);
type Shared = Arc<Mutex<Record>>;

static JOBS: LazyLock<Mutex<HashMap<Key, Shared>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

struct Work {
    key: Key,
    record: Shared,
    config: Config,
    book: Book,
}

static SENDER: Mutex<Option<mpsc::UnboundedSender<Work>>> = Mutex::new(None);

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The queue and failure state of a job, as the reader page reads it. Keys sort like Flask's `jsonify`.
fn snapshot(record: &Record) -> serde_json::Value {
    if record.server_unreachable {
        return json!({"pages_done": record.pages_done, "pages_total": record.pages_total, "reason": "server_unreachable", "status": record.status.name()});
    }
    json!({"pages_done": record.pages_done, "pages_total": record.pages_total, "status": record.status.name()})
}

fn visible(record: &Record) -> bool {
    match record.status {
        Status::Queued | Status::Processing => true,
        Status::Failed => record
            .finished_at
            .is_some_and(|at| at.elapsed() < Duration::from_secs(FAILED_VISIBLE_SECONDS)),
        Status::Done => false,
    }
}

fn prune(jobs: &mut HashMap<Key, Shared>) {
    jobs.retain(|_, record| visible(&lock(record)));
}

/// `ocr_job_state`: the queued, running or recently failed job of a book format; never queues anything.
pub fn job_state(book_id: i64, format: &str) -> Option<serde_json::Value> {
    let mut jobs = lock(&JOBS);
    prune(&mut jobs);
    jobs.get(&(book_id, format.to_ascii_uppercase()))
        .map(|record| snapshot(&lock(record)))
}

/// `OcrQueueFullError`.
#[derive(Debug, PartialEq, Eq)]
pub struct QueueFull;

/// `queue_book_ocr`: queue OCR for one book format, or return the state of the job already queued or running.
/// Must be called inside a Tokio runtime (the worker is a task on it).
pub fn queue_book_ocr(
    config: &Config,
    book: &Book,
    format: &str,
) -> Result<serde_json::Value, QueueFull> {
    let key: Key = (book.id, format.to_ascii_uppercase());
    let mut jobs = lock(&JOBS);
    prune(&mut jobs);
    if let Some(existing) = jobs.get(&key) {
        let record = lock(existing);
        if record.status != Status::Failed {
            return Ok(snapshot(&record));
        }
    }
    let pending = jobs
        .values()
        .filter(|record| matches!(lock(record).status, Status::Queued | Status::Processing))
        .count();
    if pending >= MAX_PENDING_JOBS {
        return Err(QueueFull);
    }
    let record = Arc::new(Mutex::new(Record {
        status: Status::Queued,
        pages_done: 0,
        pages_total: 0,
        finished_at: None,
        server_unreachable: false,
    }));
    jobs.insert(key.clone(), record.clone());
    let state = snapshot(&lock(&record));
    drop(jobs);
    tracing::info!("[ocr] Queued {} of book {}", key.1, book.id);
    submit(Work {
        key,
        record,
        config: config.clone(),
        book: book.clone(),
    });
    Ok(state)
}

/// Hand the work to the worker; start a new worker when the previous one went away with its runtime.
fn submit(work: Work) {
    let mut sender = lock(&SENDER);
    let work = match sender.as_ref() {
        Some(existing) => match existing.send(work) {
            Ok(()) => return,
            Err(error) => error.0,
        },
        None => work,
    };
    let (new_sender, receiver) = mpsc::unbounded_channel();
    tokio::spawn(worker(receiver));
    let _ = new_sender.send(work);
    *sender = Some(new_sender);
}

async fn worker(mut receiver: mpsc::UnboundedReceiver<Work>) {
    while let Some(work) = receiver.recv().await {
        let _ = tokio::task::spawn_blocking(move || run_queued(&work)).await;
    }
}

fn run_queued(work: &Work) {
    lock(&work.record).status = Status::Processing;
    let progress = |done: u64, total: u64| {
        let mut record = lock(&work.record);
        record.pages_done = done;
        record.pages_total = total;
    };
    let outcome =
        ocr_extract::scan_book_ocr(&work.config, &work.book, &work.key.1, Some(&progress));
    let mut record = lock(&work.record);
    match outcome {
        Ok(()) => record.status = Status::Done,
        Err(error) => {
            tracing::error!(
                "[ocr] Queued OCR of book {} ({}) failed: {error}",
                work.key.0,
                work.key.1
            );
            record.status = Status::Failed;
            record.server_unreachable = error.is_server_unreachable();
        }
    }
    record.finished_at = Some(Instant::now());
}

// ------------------------------------------------------------------------------------------------ the scan

type Hook = Box<dyn Fn() + Send + Sync>;
static FULL_SCAN_HOOK: OnceLock<Hook> = OnceLock::new();

/// Register what runs after a full scan finished (Python: `rebuild_corpus`, whose failure only leaves the previous
/// corpus statistics in place). The hook must log its own failures; it runs on the job's blocking thread. Not called
/// for a scan of selected books, nor for a cancelled one.
pub fn set_full_scan_hook(hook: impl Fn() + Send + Sync + 'static) -> bool {
    FULL_SCAN_HOOK.set(Box::new(hook)).is_ok()
}

/// One row of the scan: a PDF or EPUB format of a book.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanRow {
    pub book: i64,
    pub format: String,
    pub name: String,
    pub path: String,
}

/// `TaskOcrScan._get_book_formats`.
pub fn scan_rows(metadata_db: &Path, book_ids: &[i64]) -> Result<Vec<ScanRow>, String> {
    let connection = Connection::open_with_flags(metadata_db, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| e.to_string())?;
    let mut statement = connection
        .prepare(
            "SELECT b.id, upper(d.format), d.name, b.path FROM books b JOIN data d ON d.book = b.id
             WHERE d.format IN ('PDF', 'EPUB') ORDER BY b.id, d.format",
        )
        .map_err(|e| e.to_string())?;
    let rows = statement
        .query_map([], |row| {
            Ok(ScanRow {
                book: row.get(0)?,
                format: row.get(1)?,
                name: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                path: row.get::<_, Option<String>>(3)?.unwrap_or_default(),
            })
        })
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    Ok(rows
        .into_iter()
        .filter(|row| book_ids.is_empty() || book_ids.contains(&row.book))
        .collect())
}

/// `TaskOcrScan`: precompute the OCR cache of every PDF/EPUB (or of `book_ids`). Cancellable.
pub struct OcrScan {
    pub metadata_db: PathBuf,
    pub config: Config,
    /// Sorted, unique, positive; empty means the whole library.
    pub book_ids: Vec<i64>,
    pub scheduled: bool,
}

impl OcrScan {
    pub fn new(metadata_db: PathBuf, config: Config, book_ids: &[i64], scheduled: bool) -> Self {
        let mut ids: Vec<i64> = book_ids.iter().copied().filter(|id| *id > 0).collect();
        ids.sort_unstable();
        ids.dedup();
        Self {
            metadata_db,
            config,
            book_ids: ids,
            scheduled,
        }
    }
}

impl Job for OcrScan {
    fn name(&self) -> String {
        "OCR scan".to_owned()
    }

    fn cancellable(&self) -> bool {
        true
    }

    fn run(self: Box<Self>, ctx: &Ctx) -> Result<(), String> {
        let rows = scan_rows(&self.metadata_db, &self.book_ids)?;
        let total = rows.len();
        if total == 0 {
            ctx.message("No PDF or EPUB files require OCR");
            return Ok(());
        }
        let (mut ready, mut skipped, mut failed) = (0usize, 0usize, 0usize);
        let mut unreachable_run = 0usize;
        for (index, row) in rows.iter().enumerate() {
            if ctx.cancelled() {
                return Ok(());
            }
            ctx.message(format!("Scanning {}: {}", row.format, row.name));
            let book = Book {
                id: row.book,
                path: row.path.clone(),
                name: row.name.clone(),
            };
            let outcome = ocr_extract::scan_book_ocr(&self.config, &book, &row.format, None);
            // A books-long run of refused connections is an outage, not a bad file: stop and say so, instead of
            // skipping the rest of the library and reporting "complete" (2026-12-09: 1,272 books in 3 s).
            if outcome.as_ref().is_err_and(OcrError::is_server_unreachable) {
                unreachable_run += 1;
                if unreachable_run >= MAX_UNREACHABLE_RUN {
                    return Err(format!(
                        "OCR server unreachable: {unreachable_run} requests in a row got no answer \
                         (stopped at book {} after {ready} ready, {skipped} skipped). Start TurboOCR and run the scan again.",
                        row.book
                    ));
                }
            } else {
                unreachable_run = 0;
            }
            match outcome {
                Ok(()) => ready += 1,
                Err(
                    error
                    @ (OcrError::NotFound(_) | OcrError::Unavailable(_) | OcrError::NoText(_)),
                ) => {
                    skipped += 1;
                    tracing::warn!(
                        "[ocr] Skipped book {} format {}: {error}",
                        row.book,
                        row.format
                    );
                }
                Err(error) => {
                    failed += 1;
                    tracing::error!(
                        "[ocr] Failed book {} format {}: {error}",
                        row.book,
                        row.format
                    );
                }
            }
            ctx.progress((index + 1) as f64 / total as f64);
        }
        if self.book_ids.is_empty()
            && let Some(hook) = FULL_SCAN_HOOK.get()
        {
            hook();
        }
        ctx.message(format!(
            "OCR scan complete: {ready} ready, {skipped} skipped, {failed} failed"
        ));
        Ok(())
    }
}

// ------------------------------------------------------------------------------------------------ POST /ocr/scan

const FORBIDDEN: (&str, &str) = (
    "Only administrators can use this maintenance action.",
    "Hanya administrator yang dapat menggunakan tindakan pemeliharaan ini.",
);

fn json_response(status: StatusCode, value: &serde_json::Value) -> Response {
    let mut response = (status, value.to_string()).into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    response
}

fn csrf_form(headers: &HeaderMap, body: &Bytes) -> Vec<(String, String)> {
    let mut form = parse_form(&String::from_utf8_lossy(body));
    if let Some(token) = headers
        .get("x-csrftoken")
        .and_then(|value| value.to_str().ok())
        .filter(|token| !token.is_empty())
    {
        form.push(("csrf_token".to_owned(), token.to_owned()));
    }
    form
}

/// `POST /ocr/scan` (`cps/admin.py::queue_ocr_scan`): admin + CSRF, queue a manual full scan and answer
/// `{"success": true, "message": "OCR scan queued", "task_id": "<n>"}`.
pub async fn scan_handler(State(state): State<Arc<AppState>>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let headers = parts.headers;
    let body = axum::body::to_bytes(body, 16 * 1024 * 1024)
        .await
        .unwrap_or_default();
    let admin = match require_admin(&state, &headers, parts.uri.path(), FORBIDDEN).await {
        Ok(admin) => admin,
        Err(response) => return *response,
    };
    if !csrf_ok(
        &state,
        &headers,
        &csrf_form(&headers, &body),
        &admin.secret,
        now(),
    )
    .await
    {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({"success": false, "message": "CSRF token missing or invalid"}),
        );
    }
    let settings = match state.settings().await {
        Ok(settings) => settings,
        Err(error) => {
            return json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                &json!({"success": false, "message": error}),
            );
        }
    };
    let job = OcrScan::new(
        settings.metadata_db(),
        Config {
            library: settings.book_path().to_path_buf(),
            cache_dir: state.ocr_cache_directory.clone(),
            index_fulltext: true,
        },
        &[],
        false,
    );
    let task_id = state.queue().add(Some(&admin.name), job, false);
    json_response(
        StatusCode::OK,
        &json!({"success": true, "message": "OCR scan queued", "task_id": task_id.to_string()}),
    )
}

/// The scheduled variant (`TaskOcrScan(trigger_type="scheduled")`) for the scheduler to add with
/// `Queue::add_scheduled(job, false)` when `schedule_ocr_scan` is on.
pub fn scheduled_scan(state: &AppState, settings: &crate::settings::Settings) -> OcrScan {
    OcrScan::new(
        settings.metadata_db(),
        Config {
            library: settings.book_path().to_path_buf(),
            cache_dir: state.ocr_cache_directory.clone(),
            index_fulltext: true,
        },
        &[],
        true,
    )
}
