//! The full-text index: rebuild it from the OCR/EPUB cache, and keep it current when Flask writes new text.
//!
//! A port of `cps/tasks/fulltext_index.py` and the queue route behind the admin button (both deleted 2026-11-30).
//! Nothing here runs OCR: a format without cached text is skipped. Every (book, format) with cached text is indexed, so
//! a book with both a PDF and an EPUB has both searchable; a book that has left the library is removed from the index.
//!
//! Two callers, one writer:
//! - `POST /fulltext/run` (admin + CSRF, the dashboard button) starts a rebuild in this process and returns at once. It
//!   is one job at a time; a second click says so. `GET /admin/fulltext/status` reports progress.
//! - `POST /internal/fulltext/{replace,delete-book,delete-format}` are **loopback only** (Caddy reaches this process from
//!   another container, so a peer address of 127.0.0.1 proves a local caller): Flask's OCR job and editor call them
//!   after fresh text, a deleted book or a deleted format.
//!
//! Parallel writers: measured 2,087 chunks/s with one writer, 3,336 with four and 3,434 with eight (replacing existing
//! rows on a populated table), so [`WRITERS`] is four.

use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use axum::Router;
use axum::body::Bytes;
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use futures_util::stream::{self, StreamExt};
use rusqlite::OptionalExtension;

use crate::AppState;
use crate::admin::require_admin;
use crate::luxir::Luxir;
use crate::ocr_status::{CacheKey, load_ready, mtime_ns};
use crate::twofa::now;

/// Index writers: four is where the measured throughput stops improving.
const WRITERS: usize = 4;

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/fulltext/run", post(run))
        .route("/admin/fulltext/status", get(status))
        .route("/internal/fulltext/replace", post(internal_replace))
        .route("/internal/fulltext/delete-book", post(internal_delete_book))
        .route(
            "/internal/fulltext/delete-format",
            post(internal_delete_format),
        )
}

pub struct Progress {
    running: AtomicBool,
    done: AtomicUsize,
    total: AtomicUsize,
    indexed: AtomicUsize,
    skipped: AtomicUsize,
    removed: AtomicUsize,
    message: Mutex<String>,
}

static PROGRESS: LazyLock<Arc<Progress>> = LazyLock::new(|| {
    Arc::new(Progress {
        running: AtomicBool::new(false),
        done: AtomicUsize::new(0),
        total: AtomicUsize::new(0),
        indexed: AtomicUsize::new(0),
        skipped: AtomicUsize::new(0),
        removed: AtomicUsize::new(0),
        message: Mutex::new(String::new()),
    })
});

impl Progress {
    fn set_message(&self, text: impl Into<String>) {
        *self
            .message
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = text.into();
    }

    fn message(&self) -> String {
        self.message
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn json(&self) -> serde_json::Value {
        let total = self.total.load(Ordering::Relaxed);
        let done = self.done.load(Ordering::Relaxed);
        serde_json::json!({
            "running": self.running.load(Ordering::Relaxed),
            "total": total,
            "done": done,
            "progress": if total == 0 { 0.0 } else { (done as f64 / total as f64).min(1.0) },
            "indexed": self.indexed.load(Ordering::Relaxed),
            "skipped": self.skipped.load(Ordering::Relaxed),
            "removed": self.removed.load(Ordering::Relaxed),
            "message": self.message(),
        })
    }
}

fn json(value: serde_json::Value, status: StatusCode) -> Response {
    let mut response = (status, value.to_string()).into_response();
    let headers = response.headers_mut();
    headers.insert(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("application/json"),
    );
    headers.insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("private, no-store"),
    );
    headers.insert(
        axum::http::HeaderName::from_static("cloudflare-cdn-cache-control"),
        axum::http::HeaderValue::from_static("no-store"),
    );
    response
}

/// One `books`×`data` row the rebuild considers.
#[derive(Debug, Clone)]
struct Row {
    book: i64,
    path: String,
    format: String,
    name: String,
    title: String,
    /// Plain description text, set for the `DESC` pseudo-format rows only.
    description: Option<String>,
}

fn rows(metadata_db: &Path) -> rusqlite::Result<Vec<Row>> {
    let conn = rusqlite::Connection::open_with_flags(
        metadata_db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    let mut statement = conn.prepare(
        "SELECT b.id, b.path, upper(d.format), d.name, b.title
         FROM books b JOIN data d ON d.book = b.id
         WHERE upper(d.format) IN ('PDF', 'EPUB')
         ORDER BY b.id, upper(d.format)",
    )?;
    let rows = statement.query_map([], |row| {
        Ok(Row {
            book: row.get(0)?,
            path: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
            format: row.get(2)?,
            name: row.get::<_, Option<String>>(3)?.unwrap_or_default(),
            title: row.get::<_, Option<String>>(4)?.unwrap_or_default(),
            description: None,
        })
    })?;
    rows.collect()
}

/// One `DESC` row for every book whose Calibre `comments` (description) has searchable plain text.
fn description_rows(metadata_db: &Path) -> rusqlite::Result<Vec<Row>> {
    let conn = rusqlite::Connection::open_with_flags(
        metadata_db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    let mut statement = conn.prepare(
        "SELECT b.id, COALESCE(b.title, ''), c.text
         FROM comments c JOIN books b ON b.id = c.book
         WHERE c.text IS NOT NULL AND trim(c.text) <> ''
         ORDER BY b.id",
    )?;
    let mut out = Vec::new();
    let pairs = statement.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;
    for pair in pairs {
        let (book, title, raw) = pair?;
        let plain = crate::description::to_plain(&raw);
        if !plain.trim().is_empty() {
            out.push(Row {
                book,
                path: String::new(),
                format: crate::fulltext::DESCRIPTION_FORMAT.to_owned(),
                name: String::new(),
                title,
                description: Some(plain),
            });
        }
    }
    Ok(out)
}

/// `(id, title, authors)` for the type-ahead collection: every book, or only `book_id`.
fn title_rows(
    metadata_db: &Path,
    book_id: Option<i64>,
) -> Result<Vec<(i64, String, String)>, String> {
    let conn = rusqlite::Connection::open_with_flags(
        metadata_db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .map_err(|error| error.to_string())?;
    let filter = if book_id.is_some() {
        "WHERE b.id = ?1"
    } else {
        ""
    };
    // Calibre stores a comma inside an author name as `|`.
    let sql = format!(
        "SELECT b.id, COALESCE(b.title, ''),
                COALESCE((SELECT group_concat(replace(a.name, '|', ','), '; ')
                          FROM books_authors_link l JOIN authors a ON a.id = l.author
                          WHERE l.book = b.id), '')
         FROM books b {filter}"
    );
    let mut statement = conn.prepare(&sql).map_err(|error| error.to_string())?;
    statement
        .query_map(rusqlite::params_from_iter(book_id), |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .and_then(Iterator::collect)
        .map_err(|error| error.to_string())
}

/// Rebuild the type-ahead collection from the catalogue.
async fn rebuild_titles(luxir: &Luxir, metadata_db: &Path) -> Result<(), String> {
    let metadata_db = metadata_db.to_path_buf();
    let books = tokio::task::spawn_blocking(move || title_rows(&metadata_db, None))
        .await
        .map_err(|error| error.to_string())??;
    luxir
        .rebuild_titles(&books)
        .await
        .map_err(|error| error.to_string())
}

/// The plain description of one book (normalized, empty strings dropped), or `None` when it has none.
fn description_text(metadata_db: &Path, book_id: i64) -> Result<Option<String>, String> {
    let conn = rusqlite::Connection::open_with_flags(
        metadata_db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .map_err(|error| error.to_string())?;
    let raw: Option<String> = conn
        .query_row(
            "SELECT text FROM comments WHERE book = ?1",
            [book_id],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()
        .map_err(|error| error.to_string())?
        .flatten();
    Ok(raw
        .map(|text| crate::description::to_plain(&text))
        .filter(|text| !text.trim().is_empty()))
}

/// The searchable text of one rebuild row: cached OCR/EPUB markup, or the description for `DESC`.
fn row_text(cache_directory: &Path, library: &Path, row: &Row) -> Option<String> {
    if crate::fulltext::is_description_format(&row.format) {
        return row
            .description
            .clone()
            .filter(|text| !text.trim().is_empty());
    }
    cached_text(cache_directory, library, row)
}

/// The cached, ready text of one format, or `None` (no cache entry, a gone file, a body this build cannot read).
fn cached_text(cache_directory: &Path, library: &Path, row: &Row) -> Option<String> {
    let file = library
        .join(&row.path)
        .join(format!("{}.{}", row.name, row.format.to_lowercase()));
    let meta = std::fs::metadata(&file)
        .ok()
        .filter(|meta| meta.is_file())?;
    let key = CacheKey {
        book_id: row.book,
        format: &row.format,
        name: &row.name,
        size: meta.len(),
        mtime_ns: mtime_ns(&meta)?,
    };
    load_ready(cache_directory, &key).map(|ready| ready.markdown_html)
}

/// Start the rebuild, or say that one is already running.
async fn run(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: axum::http::Uri,
) -> Response {
    let admin = match require_admin(
        &state,
        &headers,
        "/admin/view",
        (
            "Only administrators can rebuild the index.",
            "Hanya administrator yang dapat membangun ulang indeks.",
        ),
    )
    .await
    {
        Ok(admin) => admin,
        Err(response) => return *response,
    };
    // The dashboard button sends the token as a header (`plain_admin.html`); a plain form posts it as a field.
    let header_token = headers
        .get("x-csrftoken")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let token = vec![("csrf_token".to_owned(), header_token)];
    if !crate::twofa::csrf_ok(&state, &headers, &token, &admin.secret, now()).await {
        return json(
            serde_json::json!({"success": false, "message": "CSRF token missing"}),
            StatusCode::BAD_REQUEST,
        );
    }
    let _ = uri;
    let Some(luxir) = Luxir::from_env() else {
        return json(
            serde_json::json!({"success": false, "message": "Full-text search is not configured (LUXIR_URL)"}),
            StatusCode::SERVICE_UNAVAILABLE,
        );
    };
    if PROGRESS
        .running
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return json(
            serde_json::json!({"success": false, "message": "A full-text rebuild is already running"}),
            StatusCode::CONFLICT,
        );
    }
    PROGRESS.done.store(0, Ordering::Relaxed);
    PROGRESS.indexed.store(0, Ordering::Relaxed);
    PROGRESS.skipped.store(0, Ordering::Relaxed);
    PROGRESS.removed.store(0, Ordering::Relaxed);
    PROGRESS.total.store(0, Ordering::Relaxed);
    PROGRESS.set_message("Starting");
    let task = state.queue().track(Some(&admin.name), "Full-text Index");
    let progress = PROGRESS.clone();
    let data = crate::video_index::data_directory();
    tokio::spawn(async move {
        let result = async {
            rebuild(state, luxir.clone(), progress.clone(), &task).await?;
            let (videos, passages) =
                rebuild_videos(luxir, data, progress.clone(), Some(&task)).await?;
            Ok::<_, String>((videos, passages))
        }
        .await;
        match result {
            Ok((videos, passages)) => {
                task.message(format!(
                    "Indexed video search: {videos} videos, {passages} passages"
                ));
                task.finish(Ok(()));
            }
            Err(error) => {
                progress.set_message(format!("Full-text index failed: {error}"));
                task.finish(Err(error));
            }
        }
        progress.running.store(false, Ordering::Relaxed);
    });
    json(
        serde_json::json!({"success": true, "message": "Full-text index queued"}),
        StatusCode::OK,
    )
}

async fn status(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(response) = require_admin(
        &state,
        &headers,
        "/admin/view",
        (
            "Only administrators can see the index status.",
            "Hanya administrator yang dapat melihat status indeks.",
        ),
    )
    .await
    {
        return *response;
    }
    json(PROGRESS.json(), StatusCode::OK)
}

fn fresh_progress() -> Arc<Progress> {
    Arc::new(Progress {
        running: AtomicBool::new(false),
        done: AtomicUsize::new(0),
        total: AtomicUsize::new(0),
        indexed: AtomicUsize::new(0),
        skipped: AtomicUsize::new(0),
        removed: AtomicUsize::new(0),
        message: Mutex::new(String::new()),
    })
}

pub struct ReindexReport {
    pub indexed: usize,
    pub skipped: usize,
    pub removed: usize,
    pub videos: usize,
    pub passages: usize,
}

/// Index every cached format, then drop the books that have left the library.
#[tracing::instrument(level = "debug", skip(state, luxir, progress, task))]
async fn rebuild(
    state: Arc<AppState>,
    luxir: Arc<Luxir>,
    progress: Arc<Progress>,
    task: &crate::jobs::Tracker,
) -> Result<(), String> {
    let settings = match state.settings().await {
        Ok(settings) => (*settings).clone(),
        Err(error) => {
            tracing::error!("full-text rebuild: settings unavailable: {error}");
            progress.set_message(format!("Settings unavailable: {error}"));
            return Err(error);
        }
    };
    let metadata_db = settings.metadata_db();
    if let Err(error) = rebuild_titles(&luxir, &metadata_db).await {
        tracing::warn!("full-text rebuild: type-ahead titles failed: {error}");
    }
    let rows = tokio::task::spawn_blocking(move || -> rusqlite::Result<Vec<Row>> {
        let mut rows = rows(&metadata_db)?;
        rows.extend(description_rows(&metadata_db)?);
        Ok(rows)
    })
    .await;
    let rows = match rows {
        Ok(Ok(rows)) => rows,
        Ok(Err(error)) => {
            tracing::error!("full-text rebuild: cannot read the catalogue: {error}");
            progress.set_message(format!("Catalogue unavailable: {error}"));
            return Err(error.to_string());
        }
        Err(error) => {
            progress.set_message(format!("Catalogue task failed: {error}"));
            return Err(error.to_string());
        }
    };
    index_rows(
        luxir,
        rows,
        settings.book_path().to_path_buf(),
        state.ocr_cache_directory.clone(),
        progress,
        Some(task),
    )
    .await
}

async fn index_rows(
    luxir: Arc<Luxir>,
    rows: Vec<Row>,
    library: std::path::PathBuf,
    cache: std::path::PathBuf,
    progress: Arc<Progress>,
    task: Option<&crate::jobs::Tracker>,
) -> Result<(), String> {
    progress.total.store(rows.len(), Ordering::Relaxed);
    let total = rows.len().max(1) as f64;
    if let Err(error) = luxir.ensure_table().await {
        tracing::error!("full-text rebuild: {error}");
        progress.set_message(format!("Luxir unavailable: {error}"));
        return Err(error.to_string());
    }
    let mut pending: Vec<Row> = rows.clone();
    pending.shrink_to_fit();
    let writes = stream::iter(pending.into_iter().map(|row| {
        let (luxir, progress, library, cache) = (
            luxir.clone(),
            progress.clone(),
            library.clone(),
            cache.clone(),
        );
        async move {
            progress.set_message(format!("Indexing {}: {}", row.format, row.title));
            let text = tokio::task::spawn_blocking({
                let row = row.clone();
                move || row_text(&cache, &library, &row)
            })
            .await
            .ok()
            .flatten();
            let outcome = match text {
                Some(markup) => luxir
                    .replace_format(row.book, &row.format, &markup)
                    .await
                    .map(|_| ()),
                None => Err(crate::luxir::LuxirError("no cached text".to_owned())),
            };
            match outcome {
                Ok(()) => progress.indexed.fetch_add(1, Ordering::Relaxed),
                Err(_) => progress.skipped.fetch_add(1, Ordering::Relaxed),
            };
            let done = progress.done.fetch_add(1, Ordering::Relaxed) + 1;
            // The books take ~95% of the run; the video pass is the rest.
            if done.is_multiple_of(100) {
                progress.set_message(format!(
                    "Indexing books: {done} of {}",
                    progress.total.load(Ordering::Relaxed)
                ));
                if let Some(task) = task {
                    task.progress(done as f64 / total * 0.95);
                    task.message(format!(
                        "Indexing books: {done} of {}",
                        progress.total.load(Ordering::Relaxed)
                    ));
                }
            }
        }
    }))
    .buffer_unordered(WRITERS)
    .count()
    .await;
    let _ = writes;
    let in_library: std::collections::HashSet<i64> = rows.iter().map(|row| row.book).collect();
    let mut stale: Vec<i64> = luxir
        .indexed_book_ids()
        .await
        .difference(&in_library)
        .copied()
        .collect();
    stale.sort_unstable();
    for book in stale {
        if luxir.delete_book(book).await.is_ok() {
            progress.removed.fetch_add(1, Ordering::Relaxed);
        }
    }
    // A description that was removed or emptied leaves the book in the library; drop its stale DESC chunks too.
    let with_desc: std::collections::HashSet<i64> = rows
        .iter()
        .filter(|row| crate::fulltext::is_description_format(&row.format))
        .map(|row| row.book)
        .collect();
    let mut stale_desc: Vec<i64> = luxir
        .indexed_books_for_format(crate::fulltext::DESCRIPTION_FORMAT)
        .await
        .difference(&with_desc)
        .copied()
        .collect();
    stale_desc.sort_unstable();
    for book in stale_desc {
        if let Err(error) = luxir
            .delete_format(book, crate::fulltext::DESCRIPTION_FORMAT)
            .await
        {
            tracing::warn!(
                "full-text rebuild: could not remove description of book {book}: {error}"
            );
        }
    }
    let message = format!(
        "Full-text index complete: {} indexed, {} without text, {} removed",
        progress.indexed.load(Ordering::Relaxed),
        progress.skipped.load(Ordering::Relaxed),
        progress.removed.load(Ordering::Relaxed)
    );
    tracing::info!("{message}");
    progress.set_message(message.clone());
    if let Some(task) = task {
        task.message(message);
        task.progress(0.95);
    }
    Ok(())
}

async fn rebuild_videos(
    luxir: Arc<Luxir>,
    data_directory: std::path::PathBuf,
    progress: Arc<Progress>,
    task: Option<&crate::jobs::Tracker>,
) -> Result<(usize, usize), String> {
    let source = tokio::task::spawn_blocking(move || crate::video_index::load(&data_directory))
        .await
        .map_err(|error| error.to_string())??;
    progress.set_message(format!(
        "Indexing {} video titles and subtitles",
        source.len()
    ));
    progress.total.store(source.len(), Ordering::Relaxed);
    progress.done.store(0, Ordering::Relaxed);
    if let Some(task) = task {
        task.message(format!(
            "Indexing {} video titles and subtitles",
            source.len()
        ));
    }
    let (videos, passages) = luxir
        .rebuild_videos(&source)
        .await
        .map_err(|error| error.to_string())?;
    progress.done.store(videos, Ordering::Relaxed);
    progress.set_message(format!(
        "Video index complete: {videos} videos, {passages} passages"
    ));
    Ok((videos, passages))
}

/// The admin rebuild from the shell (`taratsa_backend fulltext-reindex`), so a migration or repair needs no browser
/// session. Reads the same settings, OCR cache and video catalogue the queue task does.
pub async fn reindex(
    metadata_db: &Path,
    library: &Path,
    cache: &Path,
    data_directory: Option<&Path>,
) -> Result<ReindexReport, String> {
    let Some(luxir) = Luxir::from_env() else {
        return Err("Luxir is not configured (LUXIR_URL)".to_owned());
    };
    let titles_db = metadata_db.to_path_buf();
    let metadata_db = metadata_db.to_path_buf();
    let rows = tokio::task::spawn_blocking(move || -> rusqlite::Result<Vec<Row>> {
        let mut rows = rows(&metadata_db)?;
        rows.extend(description_rows(&metadata_db)?);
        Ok(rows)
    })
    .await
    .map_err(|error| error.to_string())?
    .map_err(|error| error.to_string())?;
    rebuild_titles(&luxir, &titles_db).await?;
    let progress = fresh_progress();
    index_rows(
        luxir.clone(),
        rows,
        library.to_path_buf(),
        cache.to_path_buf(),
        progress.clone(),
        None,
    )
    .await?;
    let (videos, passages) = match data_directory {
        Some(directory) => {
            rebuild_videos(luxir, directory.to_path_buf(), progress.clone(), None).await?
        }
        None => (0, 0),
    };
    Ok(ReindexReport {
        indexed: progress.indexed.load(Ordering::Relaxed),
        skipped: progress.skipped.load(Ordering::Relaxed),
        removed: progress.removed.load(Ordering::Relaxed),
        videos,
        passages,
    })
}

// --------------------------------------------------------------------------- the Flask -> Rust push

fn loopback(address: &SocketAddr) -> bool {
    address.ip().is_loopback()
}

#[derive(serde::Deserialize)]
struct Target {
    book: i64,
    format: String,
}

fn luxir_or_503() -> Result<Arc<Luxir>, Box<Response>> {
    Luxir::from_env().ok_or_else(|| {
        Box::new(json(
            serde_json::json!({"error": "full-text search is not configured"}),
            StatusCode::SERVICE_UNAVAILABLE,
        ))
    })
}

/// Replace/remove the description chunks of one book in Luxir from the current `comments` row.
pub async fn refresh_description(
    luxir: &Luxir,
    metadata_db: &Path,
    book_id: i64,
) -> Result<usize, String> {
    let metadata_db = metadata_db.to_path_buf();
    let text = tokio::task::spawn_blocking(move || description_text(&metadata_db, book_id))
        .await
        .map_err(|error| error.to_string())??;
    match text {
        Some(text) => luxir
            .replace_format(book_id, crate::fulltext::DESCRIPTION_FORMAT, &text)
            .await
            .map_err(|error| error.to_string()),
        None => {
            luxir
                .delete_format(book_id, crate::fulltext::DESCRIPTION_FORMAT)
                .await
                .map_err(|error| error.to_string())?;
            Ok(0)
        }
    }
}

/// Rebuild the type-ahead titles in the background after a change that touches many books (an author rename).
pub fn titles_changed(metadata_db: &Path) {
    let (Some(luxir), Ok(handle)) = (Luxir::from_env(), tokio::runtime::Handle::try_current())
    else {
        return;
    };
    let metadata_db = metadata_db.to_path_buf();
    handle.spawn(async move {
        if let Err(error) = rebuild_titles(&luxir, &metadata_db).await {
            tracing::warn!("Type-ahead index rebuild failed: {error}");
        }
    });
}

/// Refresh one book's type-ahead title and description chunks in the background after a metadata save; failures are
/// logged, never fail the save (like the OCR extraction's full-text push).
pub fn book_changed(metadata_db: &Path, book_id: i64) {
    let Some(luxir) = Luxir::from_env() else {
        return;
    };
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let metadata_db = metadata_db.to_path_buf();
    handle.spawn(async move {
        let title_path = metadata_db.clone();
        match tokio::task::spawn_blocking(move || title_rows(&title_path, Some(book_id))).await {
            Ok(Ok(rows)) => {
                for (id, title, authors) in rows {
                    if let Err(error) = luxir.put_title(id, &title, &authors).await {
                        tracing::warn!("Type-ahead index of book {id} failed: {error}");
                    }
                }
            }
            Ok(Err(error)) => tracing::warn!("Type-ahead index of book {book_id} failed: {error}"),
            Err(error) => tracing::warn!("Type-ahead index of book {book_id} failed: {error}"),
        }
        if let Err(error) = refresh_description(&luxir, &metadata_db, book_id).await {
            tracing::warn!("Full-text description index of book {book_id} failed: {error}");
        }
    });
}

/// Index only book descriptions (`taratsa_backend fulltext-descriptions`), without rewriting OCR/EPUB chunks.
pub async fn reindex_descriptions(metadata_db: &Path) -> Result<usize, String> {
    let Some(luxir) = Luxir::from_env() else {
        return Err("Luxir is not configured (LUXIR_URL)".to_owned());
    };
    let metadata_db = metadata_db.to_path_buf();
    let rows = tokio::task::spawn_blocking(move || description_rows(&metadata_db))
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())?;
    luxir
        .ensure_table()
        .await
        .map_err(|error| error.to_string())?;
    let with_desc: std::collections::HashSet<i64> = rows.iter().map(|row| row.book).collect();
    let docs: Vec<(i64, String)> = rows
        .into_iter()
        .filter_map(|row| row.description.map(|text| (row.book, text)))
        .collect();
    let writes: Vec<Result<(), String>> = stream::iter(docs.into_iter().map(|(book, text)| {
        let luxir = luxir.clone();
        async move {
            luxir
                .replace_format(book, crate::fulltext::DESCRIPTION_FORMAT, &text)
                .await
                .map(|_| ())
                .map_err(|error| format!("book {book}: {error}"))
        }
    }))
    .buffer_unordered(WRITERS)
    .collect()
    .await;
    let mut indexed = 0usize;
    for result in writes {
        result?;
        indexed += 1;
    }
    let mut stale: Vec<i64> = luxir
        .indexed_books_for_format(crate::fulltext::DESCRIPTION_FORMAT)
        .await
        .difference(&with_desc)
        .copied()
        .collect();
    stale.sort_unstable();
    for book in stale {
        if let Err(error) = luxir
            .delete_format(book, crate::fulltext::DESCRIPTION_FORMAT)
            .await
        {
            tracing::warn!("description index: could not remove book {book}: {error}");
        }
    }
    Ok(indexed)
}

async fn internal_replace(
    State(state): State<Arc<AppState>>,
    ConnectInfo(address): ConnectInfo<SocketAddr>,
    body: Bytes,
) -> Response {
    if !loopback(&address) {
        return json(
            serde_json::json!({"error": "loopback only"}),
            StatusCode::FORBIDDEN,
        );
    }
    let Ok(target) = serde_json::from_slice::<Target>(&body) else {
        return json(
            serde_json::json!({"error": "expected {book, format}"}),
            StatusCode::BAD_REQUEST,
        );
    };
    if !crate::fulltext::formats_known(&target.format) {
        return json(
            serde_json::json!({"error": "unknown format"}),
            StatusCode::BAD_REQUEST,
        );
    }
    let Ok(settings) = state.settings().await else {
        return json(
            serde_json::json!({"error": "settings unavailable"}),
            StatusCode::SERVICE_UNAVAILABLE,
        );
    };
    let luxir = match luxir_or_503() {
        Ok(luxir) => luxir,
        Err(response) => return *response,
    };
    if crate::fulltext::is_description_format(&target.format) {
        let metadata_db = settings.metadata_db();
        return match refresh_description(&luxir, &metadata_db, target.book).await {
            Ok(chunks) => json(serde_json::json!({"chunks": chunks}), StatusCode::OK),
            Err(error) => json(serde_json::json!({"error": error}), StatusCode::BAD_GATEWAY),
        };
    }
    let row = Row {
        book: target.book,
        path: String::new(),
        format: target.format.to_uppercase(),
        name: String::new(),
        title: String::new(),
        description: None,
    };
    let metadata_db = settings.metadata_db();
    let book = target.book;
    let format = row.format.clone();
    let found = tokio::task::spawn_blocking(move || -> rusqlite::Result<(String, String)> {
        let conn = rusqlite::Connection::open_with_flags(
            &metadata_db,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        conn.query_row(
            "SELECT b.path, d.name FROM books b JOIN data d ON d.book = b.id
             WHERE b.id = ?1 AND upper(d.format) = ?2",
            rusqlite::params![book, format],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?.unwrap_or_default(),
                    row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                ))
            },
        )
    })
    .await;
    let row = match found {
        Ok(Ok((path, name))) => Row { path, name, ..row },
        _ => {
            return json(
                serde_json::json!({"error": "no such book format"}),
                StatusCode::NOT_FOUND,
            );
        }
    };
    let library = settings.book_path().to_path_buf();
    let cache = state.ocr_cache_directory.clone();
    let text = tokio::task::spawn_blocking({
        let row = row.clone();
        move || cached_text(&cache, &library, &row)
    })
    .await
    .ok()
    .flatten();
    let Some(markup) = text else {
        return json(
            serde_json::json!({"error": "no cached text"}),
            StatusCode::NOT_FOUND,
        );
    };
    match luxir.replace_format(row.book, &row.format, &markup).await {
        Ok(chunks) => json(serde_json::json!({"chunks": chunks}), StatusCode::OK),
        Err(error) => json(
            serde_json::json!({"error": error.to_string()}),
            StatusCode::BAD_GATEWAY,
        ),
    }
}

async fn internal_delete_book(
    State(_state): State<Arc<AppState>>,
    ConnectInfo(address): ConnectInfo<SocketAddr>,
    body: Bytes,
) -> Response {
    if !loopback(&address) {
        return json(
            serde_json::json!({"error": "loopback only"}),
            StatusCode::FORBIDDEN,
        );
    }
    let Ok(target) = serde_json::from_slice::<Target>(&body) else {
        return json(
            serde_json::json!({"error": "expected {book}"}),
            StatusCode::BAD_REQUEST,
        );
    };
    let luxir = match luxir_or_503() {
        Ok(luxir) => luxir,
        Err(response) => return *response,
    };
    match luxir.delete_book(target.book).await {
        Ok(()) => json(serde_json::json!({"deleted": target.book}), StatusCode::OK),
        Err(error) => json(
            serde_json::json!({"error": error.to_string()}),
            StatusCode::BAD_GATEWAY,
        ),
    }
}

async fn internal_delete_format(
    State(_state): State<Arc<AppState>>,
    ConnectInfo(address): ConnectInfo<SocketAddr>,
    body: Bytes,
) -> Response {
    if !loopback(&address) {
        return json(
            serde_json::json!({"error": "loopback only"}),
            StatusCode::FORBIDDEN,
        );
    }
    let Ok(target) = serde_json::from_slice::<Target>(&body) else {
        return json(
            serde_json::json!({"error": "expected {book, format}"}),
            StatusCode::BAD_REQUEST,
        );
    };
    if !crate::fulltext::formats_known(&target.format) {
        return json(
            serde_json::json!({"error": "unknown format"}),
            StatusCode::BAD_REQUEST,
        );
    }
    let luxir = match luxir_or_503() {
        Ok(luxir) => luxir,
        Err(response) => return *response,
    };
    match luxir.delete_format(target.book, &target.format).await {
        Ok(()) => json(
            serde_json::json!({"deleted": target.book, "format": target.format}),
            StatusCode::OK,
        ),
        Err(error) => json(
            serde_json::json!({"error": error.to_string()}),
            StatusCode::BAD_GATEWAY,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::{Row, description_rows, description_text, loopback, rows};
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    /// The rebuild's row query: PDF/EPUB only, one row per format, ordered, the format upper-cased.
    #[test]
    fn the_rebuild_walks_pdf_and_epub_rows_in_order() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("metadata.db");
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch(
            "CREATE TABLE books (id INTEGER PRIMARY KEY, title TEXT, path TEXT);
             CREATE TABLE data (id INTEGER PRIMARY KEY, book INTEGER, format TEXT, name TEXT);
             INSERT INTO books VALUES (2, 'Dua', '2'), (1, 'Satu', '1'), (3, 'Tiga', '3');
             INSERT INTO data VALUES (1, 2, 'epub', 'b'), (2, 2, 'PDF', 'b'), (3, 1, 'PDF', 'a'),
                                     (4, 3, 'MOBI', 'c'), (5, 3, 'PDF', 'c');",
        )
        .unwrap();
        drop(db);
        let found: Vec<Row> = rows(&path).expect("rows");
        let summary: Vec<(i64, String, String)> = found
            .iter()
            .map(|row| (row.book, row.format.clone(), row.name.clone()))
            .collect();
        assert_eq!(
            summary,
            vec![
                (1, "PDF".to_owned(), "a".to_owned()),
                (2, "EPUB".to_owned(), "b".to_owned()),
                (2, "PDF".to_owned(), "b".to_owned()),
                (3, "PDF".to_owned(), "c".to_owned()),
            ],
            "MOBI is not indexed, EPUB sorts before PDF, ids ascend"
        );
    }

    #[test]
    fn descriptions_become_plain_desc_rows_and_empty_ones_are_skipped() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("metadata.db");
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch(
            "CREATE TABLE books (id INTEGER PRIMARY KEY, title TEXT);
             CREATE TABLE comments (book INTEGER PRIMARY KEY, text TEXT);
             INSERT INTO books VALUES (1, 'Satu'), (2, 'Dua'), (3, 'Tiga'), (4, 'Empat');
             INSERT INTO comments VALUES (1, '<p>Deskripsi <b>satu</b></p>'), (2, '   '), (3, 'Polos');",
        )
        .unwrap();
        drop(db);
        let found = description_rows(&path).expect("description rows");
        let got: Vec<(i64, String, String)> = found
            .iter()
            .map(|row| {
                (
                    row.book,
                    row.format.clone(),
                    row.description.clone().unwrap_or_default(),
                )
            })
            .collect();
        assert_eq!(
            got,
            vec![
                (1, "DESC".to_owned(), "Deskripsi satu".to_owned()),
                (3, "DESC".to_owned(), "Polos".to_owned()),
            ]
        );
        assert_eq!(
            description_text(&path, 1).unwrap().as_deref(),
            Some("Deskripsi satu")
        );
        assert_eq!(description_text(&path, 2).unwrap(), None);
        assert_eq!(description_text(&path, 4).unwrap(), None);
    }

    #[test]
    fn only_a_loopback_peer_may_push() {
        assert!(loopback(&SocketAddr::new(
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            40000
        )));
        assert!(loopback(&SocketAddr::new(
            IpAddr::V6(std::net::Ipv6Addr::LOCALHOST),
            40000
        )));
        assert!(!loopback(&SocketAddr::new(
            IpAddr::V4(Ipv4Addr::new(192, 168, 32, 4)),
            40000
        )));
    }
}
