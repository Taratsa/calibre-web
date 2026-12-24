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
/// A scan stops after this many TurboOCR requests in a row got no answer at all (10 since 2026-12-21, was 3: a short
/// network blip on the GPU host ended a multi-hour scan). A book's own retry counts, so it is five books tried twice.
pub const MAX_UNREACHABLE_RUN: usize = 10;
/// Pause before the one retry of a book whose request got no answer.
const RETRY_PAUSE: Duration = Duration::from_secs(1);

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
        Ok(_) => record.status = Status::Done,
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
             WHERE d.format IN ('PDF', 'EPUB') ORDER BY b.id DESC, d.format DESC",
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

/// Cache names are compared, not their contents: the exact current key is a ready result, and any other `<id>-*.json`
/// (an older version or a changed source) is a stale result for that book.
fn prioritize_scan(rows: &mut [ScanRow], config: &Config) -> usize {
    use crate::ocr_status::{CacheKey, cache_file_name, mtime_ns};
    let mut names: Vec<String> = Vec::with_capacity(rows.len());
    let mut fresh = std::collections::HashSet::new();
    for row in rows.iter() {
        let file = config.library.join(&row.path).join(format!(
            "{}.{}",
            row.name,
            row.format.to_ascii_lowercase()
        ));
        let Some(meta) = std::fs::metadata(file)
            .ok()
            .filter(std::fs::Metadata::is_file)
        else {
            continue;
        };
        let Some(name) = mtime_ns(&meta).map(|mtime| {
            cache_file_name(&CacheKey {
                book_id: row.book,
                format: &row.format,
                name: &row.name,
                size: meta.len(),
                mtime_ns: mtime,
            })
        }) else {
            continue;
        };
        if crate::ocr_cache::exists(&config.cache_dir, &name) {
            fresh.insert((row.book, row.format.clone()));
        }
        names.push(name);
    }
    let current: std::collections::HashSet<&str> = names.iter().map(String::as_str).collect();
    let wanted: std::collections::HashSet<i64> = rows.iter().map(|row| row.book).collect();
    let mut previous = std::collections::HashSet::new();
    for (name, path) in crate::ocr_cache::files(&config.cache_dir) {
        if current.contains(name.as_str()) {
            continue;
        }
        let Some(id) = name.split_once('-').and_then(|(id, _)| id.parse().ok()) else {
            continue;
        };
        if !wanted.contains(&id) {
            continue;
        }
        // Read only the few stale candidates to learn their format; current files are settled by name above.
        let Ok(bytes) = crate::ocr_cache::read_bytes(&path) else {
            continue;
        };
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
            continue;
        };
        let Some(format) = value["request"]["format"].as_str() else {
            continue;
        };
        previous.insert((id, format.to_ascii_uppercase()));
    }
    let fresh_count = fresh.len();
    crate::analysis_job::prioritize(rows, |row| {
        let priority = if fresh.contains(&(row.book, row.format.clone())) {
            2
        } else {
            u8::from(previous.contains(&(row.book, row.format.clone())))
        };
        (priority, row.book)
    });
    fresh_count
}

/// How many newly processed files, and how many skipped or failed ones, the task message names before "+N more".
const NEW_LISTED: usize = 3;
const PROBLEMS_LISTED: usize = 3;
/// A file name is cut to this many characters in the message.
const NAME_CHARS: usize = 40;

/// One file this run extracted (it was not in the cache).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Extracted {
    book: i64,
    format: String,
    name: String,
    pages: i64,
    ocr_pages: i64,
}

/// One file the scan could not process, with the reason it gave.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Problem {
    book: i64,
    format: String,
    reason: String,
}

/// What one scan did, so its message can say which files are NEW and not only how many are ready. A rerun mostly
/// finds everything cached; the useful answer is the handful of files that were not.
#[derive(Debug, Default, PartialEq, Eq)]
struct Summary {
    total: usize,
    done: usize,
    cached: usize,
    extracted: Vec<Extracted>,
    /// Server time of PDFs that actually routed pages through OCR (EPUB parsing is local).
    pdf_server_ms: i64,
    ocr_server_ms: i64,
    skipped: Vec<Problem>,
    failed: Vec<Problem>,
}

impl Summary {
    fn record_ok(&mut self, row: &ScanRow, scanned: &ocr_extract::Scanned) {
        match scanned.source {
            ocr_extract::Source::Cached => self.cached += 1,
            ocr_extract::Source::Extracted => {
                if row.format == "PDF" {
                    self.pdf_server_ms += scanned.processing_time_ms;
                    if scanned.pages_routed_to_ocr > 0 {
                        self.ocr_server_ms += scanned.processing_time_ms;
                    }
                }
                self.extracted.push(Extracted {
                    book: row.book,
                    format: row.format.clone(),
                    name: row.name.clone(),
                    pages: scanned.page_count,
                    ocr_pages: scanned.pages_routed_to_ocr,
                });
            }
        }
    }

    fn ocr_pages_per_second(&self) -> Option<f64> {
        let ocr_pages: i64 = self
            .extracted
            .iter()
            .filter(|file| file.format == "PDF")
            .map(|file| file.ocr_pages)
            .sum();
        (ocr_pages > 0 && self.ocr_server_ms > 0)
            .then(|| ocr_pages as f64 * 1000.0 / self.ocr_server_ms as f64)
    }

    fn problem(row: &ScanRow, error: &OcrError) -> Problem {
        Problem {
            book: row.book,
            format: row.format.clone(),
            reason: error.to_string(),
        }
    }

    /// The task message: counts first, then which files are new, then what was skipped or failed.
    fn render(&self, lead: &str) -> String {
        let new = self.extracted.len();
        let mut out = format!("{lead}: ");
        if new == 0 {
            out.push_str("no new files");
        } else {
            out.push_str(&format!("{new} new"));
        }
        out.push_str(&format!(
            ", {} already cached, {} skipped, {} failed (of {} files)",
            self.cached,
            self.skipped.len(),
            self.failed.len(),
            self.total
        ));
        if new > 0 {
            // The speed comes before the file lists: a reader that clips the message keeps the numbers.
            let pdfs = self.extracted.iter().filter(|file| file.format == "PDF");
            let (pages, ocr_pages) = pdfs.fold((0, 0), |(pages, ocr), file| {
                (pages + file.pages, ocr + file.ocr_pages)
            });
            if pages > 0 {
                out.push_str(&format!(
                    ". PDF pages: {pages} ({ocr_pages} by OCR), {} server time",
                    duration(self.pdf_server_ms)
                ));
                if let Some(rate) = self.ocr_pages_per_second() {
                    out.push_str(&format!(", OCR speed: {rate:.2} pages/s"));
                }
            }
            out.push_str(". New: ");
            out.push_str(&list(
                self.extracted.iter().map(Extracted::describe),
                NEW_LISTED,
            ));
        }
        for (label, problems) in [("Skipped", &self.skipped), ("Failed", &self.failed)] {
            if !problems.is_empty() {
                out.push_str(&format!(". {label}: "));
                out.push_str(&list(
                    problems.iter().map(Problem::describe),
                    PROBLEMS_LISTED,
                ));
            }
        }
        out
    }
}

impl Extracted {
    fn describe(&self) -> String {
        let size = if self.format == "PDF" && self.pages > 0 {
            format!(", {} p", self.pages)
        } else {
            String::new()
        };
        format!(
            "#{} {} \"{}\"{size}",
            self.book,
            self.format,
            shorten(&self.name)
        )
    }
}

impl Problem {
    fn describe(&self) -> String {
        format!("#{} {} ({})", self.book, self.format, shorten(&self.reason))
    }
}

/// `a; b; c; +N more` for the first `limit` items.
fn list(items: impl Iterator<Item = String>, limit: usize) -> String {
    let items: Vec<String> = items.collect();
    let mut out = items
        .iter()
        .take(limit)
        .cloned()
        .collect::<Vec<_>>()
        .join("; ");
    if items.len() > limit {
        out.push_str(&format!("; +{} more", items.len() - limit));
    }
    out
}

/// One line, at most [`NAME_CHARS`] characters: file names and error texts can hold newlines and are not bounded.
fn shorten(text: &str) -> String {
    let flat: String = text
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let flat = flat.trim();
    if flat.chars().count() <= NAME_CHARS {
        return flat.to_owned();
    }
    let mut cut: String = flat.chars().take(NAME_CHARS).collect();
    cut.push('\u{2026}');
    cut
}

/// `4m12s`, `1h05m`, `37s`.
fn duration(ms: i64) -> String {
    let seconds = (ms.max(0) + 500) / 1000;
    let (hours, minutes, seconds) = (seconds / 3600, seconds % 3600 / 60, seconds % 60);
    if hours > 0 {
        format!("{hours}h{minutes:02}m")
    } else if minutes > 0 {
        format!("{minutes}m{seconds:02}s")
    } else {
        format!("{seconds}s")
    }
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

    fn parallel_safe(&self) -> bool {
        true
    }

    fn cancellable(&self) -> bool {
        true
    }

    fn run(self: Box<Self>, ctx: &Ctx) -> Result<(), String> {
        let message = run_scan(
            &self.metadata_db,
            &self.config,
            &self.book_ids,
            &mut |text| ctx.message(text),
            &|fraction| ctx.progress(fraction),
            &mut || ctx.cancelled(),
        )?;
        ctx.message(message);
        Ok(())
    }
}

/// The scan loop, with the job's notifications passed in so the `ocr-scan` subcommand can run it without a queue
/// (no admin browser session is needed to retry skipped books). Returns the message the job would show.
pub fn run_scan(
    metadata_db: &Path,
    config: &Config,
    book_ids: &[i64],
    notify: &mut dyn FnMut(String),
    progress: &(dyn Fn(f64) + Sync),
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<String, String> {
    let mut rows = scan_rows(metadata_db, book_ids)?;
    let cached = prioritize_scan(&mut rows, config);
    let total = rows.len();
    let work_total = total.saturating_sub(cached);
    if total == 0 {
        return Ok("No PDF or EPUB files require OCR".to_owned());
    }
    let mut summary = Summary {
        total,
        ..Summary::default()
    };
    let mut unanswered = 0usize;
    for (index, row) in rows.iter().enumerate() {
        if cancelled() {
            return Ok(summary.render(&format!(
                "OCR scan cancelled after {} of {total} files",
                summary.done
            )));
        }
        // EPUBs and text-layer PDFs never reach OCR, so until the first OCR'd PDF finishes there is no rate to show.
        let rate = summary
            .ocr_pages_per_second()
            .map(|rate| format!("{rate:.2} pages/s"))
            .unwrap_or_else(|| "waiting for the first OCR'd PDF".to_owned());
        let rate = format!(", OCR speed: {rate}");
        notify(format!(
            "Scanning {}: {} ({} of {total}, {} new so far{rate})",
            row.format,
            row.name,
            index + 1,
            summary.extracted.len()
        ));
        let book = Book {
            id: row.book,
            path: row.path.clone(),
            name: row.name.clone(),
        };
        let mut attempt = 0;
        let on_progress = |done: u64, pages: u64| {
            if pages == 0 || work_total == 0 {
                return;
            }
            let fraction = (index as f64 + done as f64 / pages as f64) / work_total as f64;
            progress(fraction.min(0.999));
        };
        let on_progress: ocr_extract::Progress<'_> = &on_progress;
        let outcome = loop {
            let outcome = ocr_extract::scan_book_ocr(config, &book, &row.format, Some(on_progress));
            if !outcome.as_ref().is_err_and(OcrError::is_server_unreachable) {
                // A success or a server answer (HTTP error, incomplete result) proves it is up. A file
                // error neither proves that nor ends the run, so it leaves the count alone.
                if !outcome.as_ref().is_err_and(|error| {
                    matches!(error, OcrError::NotFound(_) | OcrError::NoText(_))
                }) {
                    unanswered = 0;
                }
                break outcome;
            }
            // One stuck upload is not an outage (2026-12-14: 45 MB PDFs got no answer, then a clean
            // retry of the next file succeeded), so the same book is tried once more before it counts.
            unanswered += 1;
            if unanswered >= MAX_UNREACHABLE_RUN {
                return Err(format!(
                    "OCR server unreachable: {unanswered} requests in a row got no answer \
                     (stopped at book {} after {} ready, {} of them new, {} skipped). Start TurboOCR and run the scan again.",
                    row.book,
                    summary.cached + summary.extracted.len(),
                    summary.extracted.len(),
                    summary.skipped.len()
                ));
            }
            if attempt == 0 {
                attempt = 1;
                std::thread::sleep(RETRY_PAUSE);
                continue;
            }
            break outcome;
        };
        match outcome {
            Ok(scanned) => summary.record_ok(row, &scanned),
            Err(
                error @ (OcrError::NotFound(_) | OcrError::Unavailable(_) | OcrError::NoText(_)),
            ) => {
                tracing::warn!(
                    "[ocr] Skipped book {} format {}: {error}",
                    row.book,
                    row.format
                );
                summary.skipped.push(Summary::problem(row, &error));
            }
            Err(error) => {
                tracing::error!(
                    "[ocr] Failed book {} format {}: {error}",
                    row.book,
                    row.format
                );
                summary.failed.push(Summary::problem(row, &error));
            }
        }
        summary.done = index + 1;
        let fraction = if work_total > 0 {
            ((index + 1).min(work_total) as f64 / work_total as f64).min(0.999)
        } else {
            ((index + 1) as f64 / total as f64).min(0.999)
        };
        progress(fraction);
    }
    if book_ids.is_empty()
        && let Some(hook) = FULL_SCAN_HOOK.get()
    {
        hook();
    }
    Ok(summary.render("OCR scan complete"))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_results_precede_stale_and_current_ocr() {
        use crate::ocr_status::{CacheKey, cache_file_name, mtime_ns};
        let directory = tempfile::tempdir().unwrap();
        let config = Config {
            library: directory.path().join("library"),
            cache_dir: directory.path().join("cache"),
            index_fulltext: false,
        };
        std::fs::create_dir_all(&config.library).unwrap();
        std::fs::create_dir_all(&config.cache_dir).unwrap();
        let mut rows: Vec<_> = [10, 20, 30, 40, 50, 60]
            .into_iter()
            .map(|book| ScanRow {
                book,
                format: "PDF".into(),
                name: book.to_string(),
                path: String::new(),
            })
            .collect();
        rows.push(ScanRow {
            book: 20,
            format: "EPUB".into(),
            name: "20".into(),
            path: String::new(),
        });
        for row in &rows {
            let path = config.library.join(format!("{}.pdf", row.name));
            std::fs::write(&path, b"fixture").unwrap();
            if [10, 40].contains(&row.book) {
                continue;
            }
            let meta = std::fs::metadata(path).unwrap();
            let key = CacheKey {
                book_id: row.book,
                format: "PDF",
                name: &row.name,
                size: meta.len(),
                mtime_ns: mtime_ns(&meta).unwrap(),
            };
            let name = if [20, 50].contains(&row.book) {
                format!("{}-old.json", row.book)
            } else {
                cache_file_name(&key)
            };
            std::fs::write(
                config.cache_dir.join(name),
                serde_json::json!({
                    "request": {"book_id": row.book, "format": "PDF"},
                    "result": {"status": "ready", "markdown_html": "text", "page_count": 1,
                        "pages_routed_to_ocr": 1, "processing_time_ms": 1}
                })
                .to_string(),
            )
            .unwrap();
        }
        let cached = prioritize_scan(&mut rows, &config);
        assert_eq!(cached, 2, "only the fresh cache entries count as cached");
        let order: Vec<_> = rows
            .iter()
            .map(|row| (row.book, row.format.as_str()))
            .collect();
        assert_eq!(
            order,
            [
                (40, "PDF"),
                (20, "EPUB"),
                (10, "PDF"),
                (50, "PDF"),
                (20, "PDF"),
                (60, "PDF"),
                (30, "PDF")
            ]
        );
    }

    fn extracted(book: i64, format: &str, name: &str, pages: i64, ocr_pages: i64) -> Extracted {
        Extracted {
            book,
            format: format.to_owned(),
            name: name.to_owned(),
            pages,
            ocr_pages,
        }
    }

    #[test]
    fn a_rerun_with_nothing_new_says_so() {
        let summary = Summary {
            total: 27468,
            done: 27468,
            cached: 27453,
            skipped: (0..15)
                .map(|book| Problem {
                    book,
                    format: "PDF".to_owned(),
                    reason: "File is not a PDF".to_owned(),
                })
                .collect(),
            ..Summary::default()
        };
        let message = summary.render("OCR scan complete");
        assert!(
            message.starts_with(
                "OCR scan complete: no new files, 27453 already cached, 15 skipped, 0 failed (of 27468 files)"
            ),
            "{message}"
        );
        // Three skipped files are named; the other twelve are counted.
        assert!(message.contains("+12 more"), "{message}");
        assert!(!message.contains("New:"), "{message}");
    }

    #[test]
    fn ocr_rate_excludes_text_layer_pages_and_epubs() {
        let mut summary = Summary {
            pdf_server_ms: 40_000,
            ocr_server_ms: 10_000,
            ..Summary::default()
        };
        summary.extracted.push(extracted(1, "PDF", "ocr", 20, 10));
        summary
            .extracted
            .push(extracted(2, "PDF", "text layer", 100, 0));
        summary.extracted.push(extracted(3, "EPUB", "epub", 500, 0));

        assert_eq!(summary.ocr_pages_per_second(), Some(1.0));
    }

    #[test]
    fn ocr_rate_is_unavailable_without_ocr_pages_or_server_time() {
        assert_eq!(Summary::default().ocr_pages_per_second(), None);
        let mut summary = Summary::default();
        summary
            .extracted
            .push(extracted(1, "PDF", "text layer", 10, 0));
        assert_eq!(summary.ocr_pages_per_second(), None);
    }
    #[test]
    fn new_files_are_listed_with_pages_and_the_list_is_capped() {
        let mut summary = Summary {
            total: 30,
            done: 30,
            cached: 18,
            pdf_server_ms: 252_000,
            ocr_server_ms: 252_000,
            ..Summary::default()
        };
        summary
            .extracted
            .push(extracted(7, "PDF", "Laporan", 120, 100));
        summary.extracted.push(extracted(8, "EPUB", "Novel", 12, 0));
        for book in 100..110 {
            summary.extracted.push(extracted(book, "EPUB", "X", 1, 0));
        }
        let message = summary.render("OCR scan complete");
        assert!(
            message.starts_with(
                "OCR scan complete: 12 new, 18 already cached, 0 skipped, 0 failed (of 30 files)"
            ),
            "{message}"
        );
        assert!(
            message.contains("#7 PDF \"Laporan\", 120 p; #8 EPUB \"Novel\"; "),
            "{message}"
        );
        // Three are named, the other nine are counted.
        assert!(message.contains("; +9 more"), "{message}");
        // Pages and server time cover the PDFs only: an EPUB's time is local parsing.
        assert!(
            message.contains("PDF pages: 120 (100 by OCR), 4m12s server time"),
            "{message}"
        );
        assert!(
            message.contains("4m12s server time, OCR speed: 0.40 pages/s. New: "),
            "{message}"
        );
        assert!(message.find("OCR speed").unwrap() < message.find("New: ").unwrap());
    }

    #[test]
    fn names_and_reasons_are_one_bounded_line() {
        let long = "x".repeat(200);
        let shown = shorten(&format!("a\nb\t{long}"));
        assert!(!shown.contains('\n') && !shown.contains('\t'), "{shown}");
        assert_eq!(shown.chars().count(), NAME_CHARS + 1);
        assert!(shown.ends_with('\u{2026}'));
        assert_eq!(shorten("  short  "), "short");
        // Multi-byte characters are cut on character boundaries.
        assert_eq!(
            shorten(&"\u{4eba}".repeat(70)).chars().count(),
            NAME_CHARS + 1
        );
    }

    #[test]
    fn durations_read_like_a_clock() {
        assert_eq!(duration(0), "0s");
        assert_eq!(duration(37_400), "37s");
        assert_eq!(duration(252_000), "4m12s");
        assert_eq!(duration(3_900_000), "1h05m");
        assert_eq!(duration(-5), "0s");
    }

    #[test]
    fn a_cancelled_scan_reports_progress_so_far() {
        let summary = Summary {
            total: 100,
            done: 40,
            cached: 39,
            extracted: vec![extracted(5, "EPUB", "Satu", 1, 0)],
            ..Summary::default()
        };
        let message = summary.render("OCR scan cancelled after 40 of 100 files");
        assert!(
            message.starts_with(
                "OCR scan cancelled after 40 of 100 files: 1 new, 39 already cached, 0 skipped, 0 failed (of 100 files)"
            ),
            "{message}"
        );
    }
}
