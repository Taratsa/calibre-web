//! Galeri: the photographs found on the pages of the library's PDFs.
//!
//! A scan (`gallery_scan`, the queue job below or `taratsa_backend gallery-scan`) renders PDF pages, runs the
//! RF-DETR newspaper photo detector on them and keeps each detected photo as a lossy WebP ([`WEBP_QUALITY`]) in its own SQLite file
//! (`gallery.db` beside `app.db`). It is derived data like the OCR cache: nothing here is written to `library/`, and
//! deleting `gallery.db` only costs a rescan. The public routes below serve it to the anonymous visitor under the same
//! visibility rule as every other public listing (guest language and tag filters).

use crate::AppState;
use crate::jobs::{Ctx, Job};
use axum::Router;
use axum::extract::{ConnectInfo, Path as UrlPath, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde_json::json;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

struct CacheEntry {
    expires: Instant,
    inserted: Instant,
    body: bytes::Bytes,
}

/// A small bounded TTL cache for the serialized gallery JSON. The same data is served to every guest as long as the
/// guest language/tag filter is in the key; settings changes and scan writes are picked up after [`CACHE_TTL`].
pub(crate) struct ResponseCache {
    entries: std::sync::Mutex<HashMap<String, CacheEntry>>,
    ttl: Duration,
    max_entries: usize,
    max_bytes: usize,
}

impl Default for ResponseCache {
    fn default() -> Self {
        Self::new(CACHE_TTL, CACHE_MAX_ENTRIES, CACHE_MAX_BYTES)
    }
}

impl ResponseCache {
    fn new(ttl: Duration, max_entries: usize, max_bytes: usize) -> Self {
        Self {
            entries: std::sync::Mutex::new(HashMap::new()),
            ttl,
            max_entries,
            max_bytes,
        }
    }

    pub(crate) fn get(&self, key: &str) -> Option<bytes::Bytes> {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        if let Some(entry) = entries.get(key) {
            if entry.expires > now {
                return Some(entry.body.clone());
            }
            entries.remove(key);
        }
        None
    }

    pub(crate) fn insert(&self, key: String, body: bytes::Bytes) {
        if body.len() > self.max_bytes {
            return;
        }
        let now = Instant::now();
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.retain(|_, entry| entry.expires > now);
        let mut total: usize = entries.values().map(|entry| entry.body.len()).sum();
        while entries.len() >= self.max_entries || total + body.len() > self.max_bytes {
            let Some(oldest) = entries
                .iter()
                .min_by_key(|(_, entry)| entry.inserted)
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            if let Some(removed) = entries.remove(&oldest) {
                total -= removed.body.len();
            }
        }
        entries.insert(
            key,
            CacheEntry {
                expires: now + self.ttl,
                inserted: now,
                body,
            },
        );
    }
}

/// Key the cache by route, library, guest filter and normalized query; a config or filter change cannot reuse a
/// response for different visibility rules.
fn cache_key(
    route: &str,
    settings: &crate::settings::Settings,
    filter: &str,
    values: &[rusqlite::types::Value],
    detail: &str,
) -> String {
    format!(
        "{route}|{}|{filter}|{values:?}|{detail}",
        settings.metadata_db().display()
    )
}

/// The JSON response used by every gallery route: short public cache header and nosniff.
fn json_bytes_ok(body: bytes::Bytes) -> Response {
    let mut response = (StatusCode::OK, body).into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=60, s-maxage=60"),
    );
    headers.insert(
        header::HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    response
}

/// Runs the CPU-heavy scan at a lower Linux nice value so request handler threads win under host contention. The
/// detector's ONNX threads and `pdf_render` children inherit it. Dropping the guard restores the blocking worker thread.
pub(crate) struct LowerPriority {
    #[cfg(target_os = "linux")]
    previous: libc::c_int,
}

impl LowerPriority {
    pub(crate) fn enter() -> Option<Self> {
        #[cfg(target_os = "linux")]
        {
            // SAFETY: PRIO_PROCESS with who=0 addresses the calling thread; both calls take scalar arguments.
            let previous = unsafe { libc::getpriority(libc::PRIO_PROCESS, 0) };
            if previous < 0 {
                return None;
            }
            let target = (previous + 10).min(19);
            if target <= previous {
                return None;
            }
            if unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, target) } != 0 {
                return None;
            }
            Some(Self { previous })
        }
        #[cfg(not(target_os = "linux"))]
        {
            None
        }
    }
}

impl Drop for LowerPriority {
    fn drop(&mut self) {
        #[cfg(target_os = "linux")]
        {
            // SAFETY: same scalar thread-priority call as above; restores the earlier value.
            unsafe {
                libc::setpriority(libc::PRIO_PROCESS, 0, self.previous);
            }
        }
    }
}

/// Lossy quality shared by stored photos and gallery thumbnails.
pub const WEBP_QUALITY: f32 = 75.0;

/// Photographs per page of `GET /api/gallery`.
pub const PAGE_SIZE: i64 = 24;
/// Longest side of the grid thumbnail (`?size=sm`).
const THUMB_EDGE: u32 = 480;
const MEDIUM_EDGE: u32 = 960;
static THUMBNAILS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
/// Uncached JSON queries scan every photo row, so only a few run at once; searches (`?q=`, which crawlers multiply
/// without end) have their own slots so they cannot keep the gallery itself from being served.
static SEARCHES: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
static QUERIES: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
/// The longest a request waits for a slot (or for the identical query in flight) before it is told to come back.
const QUERY_WAIT: Duration = Duration::from_secs(2);
const JOB_NAME: &str = "Photo Gallery Scan";
/// How long the serialized gallery API responses are kept (same window as their `Cache-Control: max-age=60`).
const CACHE_TTL: Duration = Duration::from_secs(60);
const CACHE_MAX_ENTRIES: usize = 256;
const CACHE_MAX_BYTES: usize = 64 * 1024 * 1024;

/// Schema version in `PRAGMA user_version`: 0 is a new file (or the first release, which had one `scans` row per book
/// and a NOT NULL score), 4 is the current layout (3 lacked the captions in the book index, 2 `ix_photos_best`).
const VERSION: i64 = 4;

/// One row per scanned file: a book's PDF and its EPUB are scanned (and replaced) independently. For a PDF `done` counts
/// pages, for an EPUB the images of its reading order.
const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS scans (
    book INTEGER NOT NULL,
    format TEXT NOT NULL DEFAULT 'pdf',
    source TEXT NOT NULL,
    done INTEGER NOT NULL,
    pages INTEGER NOT NULL,
    PRIMARY KEY (book, format)
);
CREATE TABLE IF NOT EXISTS photos (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    book INTEGER NOT NULL,
    format TEXT NOT NULL DEFAULT 'pdf',
    page INTEGER NOT NULL,
    width INTEGER NOT NULL,
    height INTEGER NOT NULL,
    score REAL,
    alt TEXT NOT NULL DEFAULT '',
    image BLOB NOT NULL
);
CREATE INDEX IF NOT EXISTS ix_photos_list ON photos (book, format, page, alt);
DROP INDEX IF EXISTS ix_photos_book;
CREATE INDEX IF NOT EXISTS ix_photos_best ON photos (book, score DESC, id);";

/// Bring a first-release file to the current layout in one transaction, keeping every photo id (they are public URLs).
fn migrate(conn: &mut Connection) -> rusqlite::Result<()> {
    let version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version >= VERSION {
        return Ok(());
    }
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    // Another process may have migrated while this one waited for the lock.
    let version: i64 = tx.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version < VERSION {
        let legacy: bool = tx
            .prepare("SELECT 1 FROM pragma_table_info('photos') WHERE name = 'format'")?
            .query_row([], |_| Ok(()))
            .optional()?
            .is_none()
            && tx
                .prepare("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'photos'")?
                .query_row([], |_| Ok(()))
                .optional()?
                .is_some();
        if legacy {
            tx.execute_batch(
                "ALTER TABLE scans RENAME TO scans_v1;
                 ALTER TABLE photos RENAME TO photos_v1;
                 DROP INDEX IF EXISTS ix_photos_book;",
            )?;
        }
        tx.execute_batch(SCHEMA)?;
        if legacy {
            tx.execute_batch(
                "INSERT INTO scans (book, format, source, done, pages)
                     SELECT book, 'pdf', source, done, pages FROM scans_v1;
                 INSERT INTO photos (id, book, format, page, width, height, score, alt, image)
                     SELECT id, book, 'pdf', page, width, height, score, '', image FROM photos_v1;
                 DROP TABLE scans_v1;
                 DROP TABLE photos_v1;",
            )?;
        }
        tx.execute_batch(&format!("PRAGMA user_version = {VERSION}"))?;
    }
    tx.commit()
}

pub fn path(app_db: &Path) -> PathBuf {
    app_db.parent().unwrap_or(Path::new(".")).join("gallery.db")
}

/// The scan store, created on first use.
pub fn open(app_db: &Path) -> rusqlite::Result<Connection> {
    let conn = Connection::open(path(app_db))?;
    conn.busy_timeout(Duration::from_secs(30))?;
    // WAL so the public routes keep reading while a scan commits page by page.
    conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;")?;
    let mut conn = conn;
    migrate(&mut conn)?;
    Ok(conn)
}

/// Identity of the PDF a scan read: a changed size or mtime means the stored photos describe another file.
pub fn source(file: &Path) -> anyhow::Result<String> {
    let meta = std::fs::metadata(file)?;
    let mtime = meta
        .modified()?
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    Ok(format!("{}-{mtime}", meta.len()))
}

/// Drop what is stored for a book: one format (`Some("pdf")`, `Some("epub")`) or, for a deleted book, all of it.
pub fn forget(app_db: &Path, book: i64, format: Option<&str>) {
    if !path(app_db).exists() {
        return;
    }
    let format = format.map(str::to_lowercase);
    let result = open(app_db).and_then(|mut conn| {
        let tx = conn.transaction()?;
        tx.execute(
            "DELETE FROM photos WHERE book = ?1 AND (?2 IS NULL OR format = ?2)",
            params![book, format],
        )?;
        tx.execute(
            "DELETE FROM scans WHERE book = ?1 AND (?2 IS NULL OR format = ?2)",
            params![book, format],
        )?;
        tx.commit()
    });
    if let Err(error) = result {
        tracing::warn!(book, %error, "cannot drop gallery photos of a deleted book");
    }
}

/// Remove what is stored for files that are no longer in the library (a deleted book or format that bypassed `forget`).
pub fn prune(app_db: &Path, metadata_db: &Path) -> Result<usize, String> {
    let live: std::collections::HashSet<(i64, String)> = {
        let conn = crate::settings::open_read_only(metadata_db).map_err(|e| e.to_string())?;
        let mut statement = conn
            .prepare("SELECT book, lower(format) FROM data WHERE upper(format) IN ('PDF', 'EPUB')")
            .map_err(|e| e.to_string())?;
        statement
            .query_map([], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|e| e.to_string())?
            .collect::<Result<_, _>>()
            .map_err(|e| e.to_string())?
    };
    let mut conn = open(app_db).map_err(|e| e.to_string())?;
    let stale: Vec<(i64, String)> = {
        let mut statement = conn
            .prepare("SELECT book, format FROM scans")
            .map_err(|e| e.to_string())?;
        statement
            .query_map([], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?
            .into_iter()
            .filter(|key| !live.contains(key))
            .collect()
    };
    let tx = conn.transaction().map_err(|e| e.to_string())?;
    for (book, format) in &stale {
        tx.execute(
            "DELETE FROM photos WHERE book = ?1 AND format = ?2",
            params![book, format],
        )
        .map_err(|e| e.to_string())?;
        tx.execute(
            "DELETE FROM scans WHERE book = ?1 AND format = ?2",
            params![book, format],
        )
        .map_err(|e| e.to_string())?;
    }
    tx.commit().map_err(|e| e.to_string())?;
    Ok(stale.len())
}

pub struct GalleryScan {
    pub app_db: PathBuf,
    pub settings: crate::settings::Settings,
    pub book: Option<i64>,
    pub limit: usize,
}

impl Job for GalleryScan {
    fn name(&self) -> String {
        JOB_NAME.to_owned()
    }

    fn cancellable(&self) -> bool {
        true
    }

    /// It writes only the `photos` and `scans` tables, which no other task touches, and reads the library files
    /// read-only, so with more than one worker it may overlap the OCR, analysis, tone and entity jobs.
    fn parallel_safe(&self) -> bool {
        true
    }

    fn run(self: Box<Self>, ctx: &Ctx) -> Result<(), String> {
        let _priority = LowerPriority::enter();
        let removed = prune(&self.app_db, &self.settings.metadata_db())?;
        let outcome = crate::gallery_scan::scan(
            &self.app_db,
            &self.settings,
            self.book,
            self.limit,
            |fraction, message| {
                ctx.progress(fraction);
                ctx.message(message);
            },
            || ctx.cancelled(),
        );
        // The detector's model and page buffers are gone after scan() returns; return their pages to the OS even
        // though glibc would keep them in the process heap.
        crate::export::release_unused_heap();
        let summary = outcome.map_err(|error| format!("{error:#}"))?;
        ctx.message(if removed > 0 {
            format!("{summary} ({removed} deleted books dropped)")
        } else {
            summary
        });
        Ok(())
    }
}

/// `POST /admin/gallery/scan`: queue a scan of every PDF that is new or changed (admin + CSRF, like the other jobs).
pub async fn scan_handler(
    State(state): State<Arc<AppState>>,
    request: axum::extract::Request,
) -> Response {
    use crate::analysis_job::authorize;
    let (parts, body) = request.into_parts();
    let body = axum::body::to_bytes(body, 1024 * 1024)
        .await
        .unwrap_or_default();
    let admin = match authorize(&state, &parts.headers, &body, parts.uri.path()).await {
        Ok(admin) => admin,
        Err(response) => return *response,
    };
    queue_scan(&state, Some(&admin.name)).await
}

/// `POST /internal/gallery/scan`: the same job for a caller on this machine (`docker exec … curl`), with no session. It
/// exists so a scan started from the shell is a queue task: it shows on `/tasks` with progress and a cancel button
/// instead of being an invisible process. Loopback only, like `/internal/fulltext/*` (Caddy reaches the backend from
/// another container, so a 127.0.0.1 peer proves a local caller).
pub async fn internal_scan_handler(
    State(state): State<Arc<AppState>>,
    ConnectInfo(address): ConnectInfo<std::net::SocketAddr>,
) -> Response {
    use crate::analysis_job::json_response;
    if !address.ip().is_loopback() {
        return json_response(
            StatusCode::FORBIDDEN,
            json!({"success": false, "message": "loopback only"}),
        );
    }
    queue_scan(&state, None).await
}

async fn queue_scan(state: &Arc<AppState>, user: Option<&str>) -> Response {
    use crate::analysis_job::json_response;
    if state
        .queue()
        .tasks()
        .iter()
        .any(|task| task.name == JOB_NAME && !task.stat.dead())
    {
        return json_response(
            StatusCode::OK,
            json!({"success": false, "message": "A gallery scan is already queued or running"}),
        );
    }
    let settings = match state.settings().await {
        Ok(settings) => (*settings).clone(),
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
            json!({"success": false, "message": "The gallery scan does not support Google Drive libraries"}),
        );
    }
    let task_id = state.queue().add(
        user,
        GalleryScan {
            app_db: state.app_db.clone(),
            settings,
            book: None,
            limit: 0,
        },
        false,
    );
    json_response(
        StatusCode::OK,
        json!({"success": true, "message": "Gallery scan queued", "task_id": task_id.to_string()}),
    )
}

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/gallery", get(list))
        .route("/api/gallery/sitemap", get(sitemap))
        .route("/api/gallery/books", get(books))
        .route("/api/gallery/decades", get(decades))
        .route("/api/gallery/{id}", get(one))
        .route("/api/gallery/{id}/image", get(image))
}

fn plain(status: StatusCode, text: &'static str) -> Response {
    let mut response = (status, text).into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// The guest's visibility rule for the public routes, or the response that refuses it.
async fn guest(
    state: &Arc<AppState>,
) -> Result<
    (
        crate::settings::Settings,
        String,
        Vec<rusqlite::types::Value>,
    ),
    Response,
> {
    let settings = match state.settings().await {
        Ok(settings) => settings,
        Err(_) => return Err(plain(StatusCode::SERVICE_UNAVAILABLE, "unavailable")),
    };
    // Same gate as /files and OAI: off means private, and a restricted column is a rule these queries do not model.
    if !settings.anonymous_browse || settings.restricted_column != 0 || settings.use_google_drive {
        return Err(plain(StatusCode::NOT_FOUND, "not found"));
    }
    let app_db = state.app_db.clone();
    let access = tokio::task::spawn_blocking(move || crate::settings::load_guest_access(&app_db))
        .await
        .ok()
        .and_then(Result::ok)
        .ok_or_else(|| plain(StatusCode::SERVICE_UNAVAILABLE, "unavailable"))?;
    let (filter, values) =
        crate::library::visibility_clause(&access.language, &access.denied, &access.allowed);
    Ok(((*settings).clone(), filter, values))
}

/// A read-only connection to the store with `metadata.db` attached as `calibre`; `None` when nothing was scanned yet.
fn reader(app_db: &Path, metadata_db: &Path) -> rusqlite::Result<Option<Connection>> {
    let file = path(app_db);
    if !file.exists() {
        return Ok(None);
    }
    // A file written by the first release is brought to the current layout once, before the first read.
    static MIGRATED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !MIGRATED.load(std::sync::atomic::Ordering::Acquire) {
        drop(open(app_db)?);
        MIGRATED.store(true, std::sync::atomic::Ordering::Release);
    }
    let conn = Connection::open_with_flags(
        &file,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(Duration::from_secs(10))?;
    conn.execute(
        "ATTACH DATABASE ?1 AS calibre",
        [crate::fts_index::read_only_uri(metadata_db)],
    )?;
    Ok(Some(conn))
}

fn photo_json(row: &rusqlite::Row<'_>) -> rusqlite::Result<serde_json::Value> {
    Ok(json!({
        "id": row.get::<_, i64>(0)?,
        "book": row.get::<_, i64>(1)?,
        "title": row.get::<_, Option<String>>(2)?.unwrap_or_default(),
        "page": row.get::<_, i64>(3)?,
        "width": row.get::<_, i64>(4)?,
        "height": row.get::<_, i64>(5)?,
        // Null for a whole image kept from an EPUB: no detector chose it.
        "score": row.get::<_, Option<f64>>(6)?,
        "format": row.get::<_, String>(7)?,
        "alt": row.get::<_, String>(8)?,
    }))
}

const SELECT: &str =
    "SELECT p.id, p.book, b.title, p.page, p.width, p.height, p.score, p.format, p.alt
    FROM main.photos p JOIN calibre.books b ON b.id = p.book";

/// The year a book was published when the catalogue can be trusted on it, else NULL: the same rule as
/// `frontend/src/utils/pubdate.ts` `reliablePubdate` (Calibre fills `pubdate` with the import date when a book has none,
/// so a date within 31 days of `timestamp`, or after it, is a placeholder) restricted to 1800..2029 like the corpus
/// decades. Keep the two in step.
macro_rules! reliable_year {
    () => {
        "(CASE WHEN b.pubdate IS NOT NULL AND substr(b.pubdate, 1, 10) <> '0101-01-01' \
              AND julianday(substr(b.pubdate, 1, 10)) IS NOT NULL \
              AND COALESCE(julianday(substr(b.timestamp, 1, 10)) - julianday(substr(b.pubdate, 1, 10)) > 31, 1) \
              AND CAST(substr(b.pubdate, 1, 4) AS INTEGER) BETWEEN 1800 AND 2029 \
         THEN CAST(substr(b.pubdate, 1, 4) AS INTEGER) END)"
    };
}

fn json_ok(value: serde_json::Value) -> Response {
    json_bytes_ok(bytes::Bytes::from(value.to_string()))
}

/// Answer from the cache, else run `query` on a blocking thread while holding one of `slots`. Identical requests wait
/// for the first one and share its answer; a request that gets no slot within [`QUERY_WAIT`] is a 503 to retry.
async fn cached<T: serde::Serialize + 'static, E: 'static>(
    state: Arc<AppState>,
    key: String,
    slots: &'static tokio::sync::Semaphore,
    query: impl FnOnce() -> Result<T, E> + Send + 'static,
) -> Response {
    if let Some(body) = state.gallery_cache.get(&key) {
        return json_bytes_ok(body);
    }
    let admitted = tokio::time::timeout(QUERY_WAIT, async {
        let flight = crate::rasters::single_flight(Path::new(&key)).await;
        match state.gallery_cache.get(&key) {
            Some(body) => Err(body),
            None => Ok((flight, slots.acquire().await)),
        }
    })
    .await;
    let (flight, permit) = match admitted {
        Ok(Err(body)) => return json_bytes_ok(body),
        Ok(Ok((flight, Ok(permit)))) => (flight, permit),
        _ => {
            let mut response = plain(StatusCode::SERVICE_UNAVAILABLE, "unavailable");
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from_static("5"));
            return response;
        }
    };
    let result = tokio::task::spawn_blocking(move || -> Option<bytes::Bytes> {
        // Held by the query itself, so a visitor who hangs up does not free the slot of a scan that is still running.
        let _held = (flight, permit);
        let body = bytes::Bytes::from(serde_json::to_vec(&query().ok()?).ok()?);
        state.gallery_cache.insert(key, body.clone());
        Some(body)
    })
    .await;
    match result {
        Ok(Some(body)) => json_bytes_ok(body),
        _ => plain(StatusCode::SERVICE_UNAVAILABLE, "unavailable"),
    }
}

/// The books a search word names in the catalogue (title, author, tag, series or publisher), into `temp.hit`.
const RESOLVE_WORD: &str = "INSERT INTO temp.hit SELECT ?1, b.id FROM calibre.books b
    WHERE lower(COALESCE(b.title, '')) LIKE ?2
    OR b.id IN (SELECT l.book FROM calibre.books_authors_link l JOIN calibre.authors a ON a.id = l.author
        WHERE lower(a.name) LIKE ?2)
    OR b.id IN (SELECT l.book FROM calibre.books_tags_link l JOIN calibre.tags t ON t.id = l.tag
        WHERE lower(t.name) LIKE ?2)
    OR b.id IN (SELECT l.book FROM calibre.books_series_link l JOIN calibre.series s ON s.id = l.series
        WHERE lower(s.name) LIKE ?2)
    OR b.id IN (SELECT l.book FROM calibre.books_publishers_link l JOIN calibre.publishers p2 ON p2.id = l.publisher
        WHERE lower(p2.name) LIKE ?2)";

async fn list(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let (settings, filter, values) = match guest(&state).await {
        Ok(value) => value,
        Err(response) => return response,
    };
    let page = query
        .get("page")
        .and_then(|value| value.parse::<i64>().ok())
        .filter(|page| *page >= 1)
        .unwrap_or(1);
    // `?book=<id>` narrows the list to one book's photographs and `?exclude=<photo id>` leaves one out (the photo the
    // visitor is already looking at). A value that is not a positive integer is ignored, like `page`.
    let positive = |name: &str| {
        query
            .get(name)
            .and_then(|value| value.parse::<i64>().ok())
            .filter(|value| *value >= 1)
    };
    let (book, exclude) = (positive("book"), positive("exclude"));
    // `?per_book=1` lists one photograph per book (its highest-scoring detection, else the first) with the newest books
    // first, for a strip that should show different books rather than the pages of one.
    let per_book = query.get("per_book").is_some_and(|value| value == "1");
    // `?q=` keeps photographs whose book (title, authors, tags, series, publisher) or EPUB caption contains every
    // word. Each word is matched case-insensitively with LIKE; quotes are stripped, at most 12 words, 200 chars.
    let words: Vec<String> = query
        .get("q")
        .map(|value| {
            value
                .trim()
                .chars()
                .take(200)
                .collect::<String>()
                .to_lowercase()
        })
        .unwrap_or_default()
        .split_whitespace()
        .map(|word| word.trim_matches('"').to_owned())
        .filter(|word| !word.is_empty())
        .take(12)
        .collect();
    // `?decade=1960` keeps the photographs of books published in 1960-1969, `?decade=none` those whose book has no
    // trustworthy year. Anything else is ignored, like `page`.
    let decade = match query.get("decade").map(String::as_str) {
        Some("none") => Some(None),
        Some(value) => value
            .parse::<i64>()
            .ok()
            .filter(|decade| (1800..=2020).contains(decade) && decade % 10 == 0)
            .map(Some),
        None => None,
    };
    let key = cache_key(
        "list",
        &settings,
        &filter,
        &values,
        &format!("{book:?}|{exclude:?}|{per_book}|{decade:?}|{words:?}|{page}"),
    );
    let app_db = state.app_db.clone();
    let slots = if words.is_empty() {
        &QUERIES
    } else {
        &SEARCHES
    };
    cached(state, key, slots, move || -> rusqlite::Result<serde_json::Value> {
        let Some(conn) = reader(&app_db, &settings.metadata_db())? else {
            return Ok(json!({"total": 0, "items": []}));
        };
        let mut filter = filter;
        let mut values = values;
        if let Some(book) = book {
            filter.push_str(" AND p.book = ?");
            values.push(book.into());
        }
        if let Some(exclude) = exclude {
            filter.push_str(" AND p.id <> ?");
            values.push(exclude.into());
        }
        // Each word must be in the book's catalogue entry or in the photo's caption. The catalogue half is resolved to
        // book ids once, for both the count and the page.
        if !words.is_empty() {
            conn.execute_batch(
                "CREATE TEMP TABLE hit (word INTEGER, book INTEGER, PRIMARY KEY (word, book)) WITHOUT ROWID",
            )?;
            let mut resolve = conn.prepare(RESOLVE_WORD)?;
            for (index, word) in (0_i64..).zip(&words) {
                let like = format!("%{word}%");
                resolve.execute(params![index, like])?;
                filter.push_str(&format!(
                    " AND (p.book IN (SELECT book FROM temp.hit WHERE word = {index}) OR lower(p.alt) LIKE ?)"
                ));
                values.push(like.into());
            }
        }
        if per_book {
            // SQLite sorts NULL scores (whole EPUB images) last in DESC order, so a detected photo wins over them.
            filter.push_str(
                " AND p.id = (SELECT q.id FROM main.photos q WHERE q.book = p.book ORDER BY q.score DESC, q.id LIMIT 1)",
            );
        }
        match decade {
            Some(Some(decade)) => {
                filter.push_str(concat!(" AND ", reliable_year!(), " / 10 * 10 = ?"));
                values.push(decade.into());
            }
            Some(None) => filter.push_str(concat!(" AND ", reliable_year!(), " IS NULL")),
            None => {}
        }
        let total: i64 = conn.query_row(
            &format!("SELECT count(*) FROM main.photos p JOIN calibre.books b ON b.id = p.book WHERE 1 = 1{}", filter),
            rusqlite::params_from_iter(values.iter()),
            |row| row.get(0),
        )?;
        let mut params: Vec<rusqlite::types::Value> = values;
        params.push(PAGE_SIZE.into());
        params.push(((page - 1).saturating_mul(PAGE_SIZE)).into());
        // Ids are sorted from the index first, so only the rows of this page are read from the table.
        let mut statement = conn.prepare(&format!(
            "{SELECT} WHERE p.id IN (SELECT p.id FROM main.photos p JOIN calibre.books b ON b.id = p.book \
                 WHERE 1 = 1{filter} ORDER BY p.book DESC, p.format DESC, p.page, p.id LIMIT ? OFFSET ?) \
             ORDER BY p.book DESC, p.format DESC, p.page, p.id"
        ))?;
        let items = statement
            .query_map(rusqlite::params_from_iter(params.iter()), photo_json)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(json!({"total": total, "items": items}))
    })
    .await
}

/// Photos of a sitemap page: a few MB of JSON and XML per request, and far under Google's 50,000-URL cap.
const SITEMAP_PAGE: i64 = 10_000;

/// One photo in the sitemap JSON. Serialized through a typed struct, avoiding 10,000 allocated JSON object maps and
/// their string keys per page.
#[derive(serde::Serialize)]
struct SitemapPhoto {
    id: i64,
    book: i64,
    page: i64,
    format: String,
    width: i64,
    height: i64,
    alt: String,
    title: String,
}

#[derive(serde::Serialize)]
struct SitemapJson {
    total: i64,
    page_size: i64,
    items: Vec<SitemapPhoto>,
}

/// `GET /api/gallery/sitemap?page=N`: every guest-visible photo, oldest id first, without image bytes.
async fn sitemap(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let (settings, filter, values) = match guest(&state).await {
        Ok(value) => value,
        Err(response) => return response,
    };
    let page = query
        .get("page")
        .and_then(|value| value.parse::<i64>().ok())
        .filter(|page| *page >= 1)
        .unwrap_or(1);
    let key = cache_key("sitemap", &settings, &filter, &values, &format!("{page}"));
    let app_db = state.app_db.clone();
    cached(state, key, &QUERIES, move || -> rusqlite::Result<SitemapJson> {
        let Some(conn) = reader(&app_db, &settings.metadata_db())? else {
            return Ok(SitemapJson {
                total: 0,
                page_size: SITEMAP_PAGE,
                items: Vec::new(),
            });
        };
        let from = " FROM main.photos p JOIN calibre.books b ON b.id = p.book WHERE 1 = 1";
        let total: i64 = conn.query_row(
            &format!("SELECT count(*){from}{filter}"),
            rusqlite::params_from_iter(values.iter()),
            |row| row.get(0),
        )?;
        let offset = (page - 1).saturating_mul(SITEMAP_PAGE);
        let mut items = Vec::new();
        if offset < total {
            let mut params = values;
            params.push(SITEMAP_PAGE.into());
            params.push(offset.into());
            let mut statement = conn.prepare(&format!(
                "SELECT p.id, p.book, p.page, p.format, p.width, p.height, p.alt, b.title{from}{filter} ORDER BY p.id LIMIT ? OFFSET ?"
            ))?;
            items = statement
                .query_map(rusqlite::params_from_iter(params.iter()), |row| {
                    Ok(SitemapPhoto {
                        id: row.get(0)?,
                        book: row.get(1)?,
                        page: row.get(2)?,
                        format: row.get(3)?,
                        width: row.get(4)?,
                        height: row.get(5)?,
                        alt: row.get(6)?,
                        title: row.get::<_, Option<String>>(7)?.unwrap_or_default(),
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
        }
        Ok(SitemapJson {
            total,
            page_size: SITEMAP_PAGE,
            items,
        })
    })
    .await
}

/// `GET /api/gallery/decades`: how many visible photographs come from books of each decade, as
/// `{decades: [[1960, n], ...] (oldest first), undated: n, total: n}`. The counts cover the whole gallery, not the
/// page being looked at. Cached for a minute like the other aggregate routes.
async fn decades(State(state): State<Arc<AppState>>) -> Response {
    let (settings, filter, values) = match guest(&state).await {
        Ok(value) => value,
        Err(response) => return response,
    };
    let key = cache_key("decades", &settings, &filter, &values, "");
    let app_db = state.app_db.clone();
    cached(state, key, &QUERIES, move || -> rusqlite::Result<serde_json::Value> {
        let Some(conn) = reader(&app_db, &settings.metadata_db())? else {
            return Ok(json!({"decades": [], "undated": 0, "total": 0}));
        };
        let mut statement = conn.prepare(&format!(
            "SELECT {} / 10 * 10 AS decade, count(*) FROM main.photos p JOIN calibre.books b ON b.id = p.book \
             WHERE 1 = 1{filter} GROUP BY decade ORDER BY decade",
            reliable_year!()
        ))?;
        let rows = statement
            .query_map(rusqlite::params_from_iter(values.iter()), |row| {
                Ok((row.get::<_, Option<i64>>(0)?, row.get::<_, i64>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let undated = rows.iter().filter(|(d, _)| d.is_none()).map(|(_, n)| n).sum::<i64>();
        let dated: Vec<_> = rows.iter().filter_map(|(d, n)| d.map(|d| json!([d, n]))).collect();
        let total = rows.iter().map(|(_, n)| n).sum::<i64>();
        Ok(json!({"decades": dated, "undated": undated, "total": total}))
    })
    .await
}

/// `GET /api/gallery/books`: `{books: [[book id, photo count], ...]}` for every visible book with a photo, so the book
/// page can link to its own gallery without a request per page view. A few thousand pairs; cached for a minute.
async fn books(State(state): State<Arc<AppState>>) -> Response {
    let (settings, filter, values) = match guest(&state).await {
        Ok(value) => value,
        Err(response) => return response,
    };
    let key = cache_key("books", &settings, &filter, &values, "");
    let app_db = state.app_db.clone();
    cached(state, key, &QUERIES, move || -> rusqlite::Result<serde_json::Value> {
        let Some(conn) = reader(&app_db, &settings.metadata_db())? else {
            return Ok(json!({"books": [], "indexable": 0, "sitemap_page_size": SITEMAP_PAGE}));
        };
        let mut indexable = 0i64;
        let mut statement = conn.prepare(&format!(
            "SELECT p.book, count(*) FROM main.photos p JOIN calibre.books b ON b.id = p.book WHERE 1 = 1{filter} GROUP BY p.book ORDER BY p.book"
        ))?;
        let books = statement
            .query_map(rusqlite::params_from_iter(values.iter()), |row| {
                let count: i64 = row.get(1)?;
                indexable += count;
                Ok(json!([row.get::<_, i64>(0)?, count]))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(json!({"books": books, "indexable": indexable, "sitemap_page_size": SITEMAP_PAGE}))
    })
    .await
}

async fn one(State(state): State<Arc<AppState>>, UrlPath(id): UrlPath<i64>) -> Response {
    let (settings, filter, values) = match guest(&state).await {
        Ok(value) => value,
        Err(response) => return response,
    };
    let app_db = state.app_db.clone();
    let result =
        tokio::task::spawn_blocking(move || -> rusqlite::Result<Option<serde_json::Value>> {
            let Some(conn) = reader(&app_db, &settings.metadata_db())? else {
                return Ok(None);
            };
            let mut params: Vec<rusqlite::types::Value> = vec![id.into()];
            params.extend(values);
            conn.query_row(
                &format!("{SELECT} WHERE p.id = ?{filter} LIMIT 1"),
                rusqlite::params_from_iter(params.iter()),
                photo_json,
            )
            .optional()
        })
        .await;
    match result {
        Ok(Ok(Some(value))) => json_ok(value),
        Ok(Ok(None)) => plain(StatusCode::NOT_FOUND, "not found"),
        _ => plain(StatusCode::SERVICE_UNAVAILABLE, "unavailable"),
    }
}

async fn image(
    State(state): State<Arc<AppState>>,
    UrlPath(id): UrlPath<i64>,
    Query(query): Query<HashMap<String, String>>,
    request_headers: HeaderMap,
) -> Response {
    let (settings, filter, values) = match guest(&state).await {
        Ok(value) => value,
        Err(response) => return response,
    };
    let (edge, suffix) = match query.get("size").map(String::as_str) {
        Some("sm") => (Some(THUMB_EDGE), "-sm"),
        Some("md") => (Some(MEDIUM_EDGE), "-md"),
        _ => (None, ""),
    };
    // A row never changes for an id, so the id and the size name the bytes. The validator only saves the transfer: the
    // photo is still looked up (without its blob) so a book hidden since the first fetch answers 404, not 304.
    let etag = format!("\"g{id}{suffix}\"");
    let unchanged = crate::cover::conditional_not_modified(&request_headers, &etag, None).is_some();
    let app_db = state.app_db.clone();
    let metadata_db = settings.metadata_db();
    // Visibility and size come first; the blob is read only when its bytes are needed.
    let size = {
        let (app_db, metadata_db) = (app_db.clone(), metadata_db.clone());
        tokio::task::spawn_blocking(move || -> Result<Option<(u32, u32)>, String> {
            let Some(conn) = reader(&app_db, &metadata_db).map_err(|e| e.to_string())? else {
                return Ok(None);
            };
            let mut params: Vec<rusqlite::types::Value> = vec![id.into()];
            params.extend(values);
            conn.query_row(
                &format!(
                    "SELECT p.width, p.height FROM main.photos p JOIN calibre.books b ON b.id = p.book WHERE p.id = ?{filter} LIMIT 1"
                ),
                rusqlite::params_from_iter(params.iter()),
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|e| e.to_string())
        })
        .await
    };
    let (width, height) = match size {
        Ok(Ok(Some(size))) => size,
        Ok(Ok(None)) => return plain(StatusCode::NOT_FOUND, "not found"),
        _ => return plain(StatusCode::SERVICE_UNAVAILABLE, "unavailable"),
    };
    if unchanged {
        let mut response = StatusCode::NOT_MODIFIED.into_response();
        let headers = response.headers_mut();
        headers.insert(header::ETAG, HeaderValue::from_str(&etag).unwrap());
        headers.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("public, max-age=86400, s-maxage=86400"),
        );
        return response;
    }
    let resize = edge.filter(|&edge| width.max(height) > edge).map(|edge| {
        let file = state
            .cache_directory
            .join("gallery")
            .join(format!("{id}{suffix}.webp"));
        (file, edge)
    });
    let mut flight = None;
    let mut permit = None;
    if let Some((file, _)) = &resize {
        if let Ok(cached) = tokio::fs::read(file).await {
            return webp_response(cached, &etag);
        }
        // Bound concurrent decodes and resizes, and make one per missing file.
        flight = Some(crate::rasters::single_flight(file).await);
        if let Ok(cached) = tokio::fs::read(file).await {
            return webp_response(cached, &etag);
        }
        permit = THUMBNAILS.acquire().await.ok();
    }
    let result = tokio::task::spawn_blocking(move || -> Result<Option<Vec<u8>>, String> {
        let _held = (flight, permit);
        let Some(conn) = reader(&app_db, &metadata_db).map_err(|e| e.to_string())? else {
            return Ok(None);
        };
        let bytes: Option<Vec<u8>> = conn
            .query_row("SELECT image FROM main.photos WHERE id = ?1", [id], |row| {
                row.get(0)
            })
            .optional()
            .map_err(|e| e.to_string())?;
        match (bytes, resize) {
            (Some(bytes), Some((file, edge))) => thumbnail(&file, &bytes, edge).map(Some),
            (bytes, _) => Ok(bytes),
        }
    })
    .await;
    match result {
        Ok(Ok(Some(bytes))) => webp_response(bytes, &etag),
        Ok(Ok(None)) => plain(StatusCode::NOT_FOUND, "not found"),
        _ => plain(StatusCode::SERVICE_UNAVAILABLE, "unavailable"),
    }
}

fn webp_response(bytes: Vec<u8>, etag: &str) -> Response {
    let mut response = (StatusCode::OK, bytes).into_response();
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("image/webp"));
    headers.insert(header::ETAG, HeaderValue::from_str(etag).unwrap());
    // The row never changes for an id (a rescan inserts new ids), so the bytes are immutable.
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=86400, s-maxage=86400"),
    );
    headers.insert(
        header::HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    response
}

/// Downscale a stored photo to `edge` on its longest side and cache it at `file`.
fn thumbnail(file: &Path, bytes: &[u8], edge: u32) -> Result<Vec<u8>, String> {
    let rgb = crate::rasters::from_bytes(bytes).map_err(|e| e.to_string())?;
    let scaled = image::DynamicImage::ImageRgb8(rgb)
        .resize(edge, edge, image::imageops::FilterType::Lanczos3)
        .into_rgb8();
    let made = crate::rasters::webp(&scaled, scaled.width(), scaled.height(), WEBP_QUALITY)
        .map_err(|e| e.to_string())?
        .to_vec();
    // A failed cache write only costs the next request another resize.
    if file
        .parent()
        .is_some_and(|dir| std::fs::create_dir_all(dir).is_ok())
    {
        let temporary = file.with_extension(format!("{}.tmp", uuid::Uuid::new_v4().simple()));
        if std::fs::write(&temporary, &made).is_ok() && std::fs::rename(&temporary, file).is_err() {
            let _ = std::fs::remove_file(&temporary);
        }
    }
    Ok(made)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A scan queued behind a running OCR scan waited until it ended (`Photo Gallery Scan` stayed "Waiting" for hours)
    /// because a job is exclusive unless it says otherwise.
    #[test]
    fn the_scan_may_run_beside_other_parallel_safe_tasks() {
        let job = GalleryScan {
            app_db: PathBuf::new(),
            settings: crate::settings::Settings::default(),
            book: None,
            limit: 0,
        };
        assert!(job.parallel_safe());
    }

    fn insert(conn: &Connection, book: i64, format: &str) {
        conn.execute(
            "INSERT INTO scans (book, format, source, done, pages) VALUES (?1, ?2, 's', 1, 3)",
            params![book, format],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO photos (book, format, page, width, height, score, alt, image) VALUES (?1, ?2, 1, 10, 10, NULL, '', x'00')",
            params![book, format],
        )
        .unwrap();
    }

    fn remaining(conn: &Connection) -> Vec<(i64, String)> {
        conn.prepare("SELECT book, format FROM photos ORDER BY id")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    #[test]
    fn a_version_2_file_gains_the_best_photo_index() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("app.db");
        open(&app)
            .unwrap()
            .execute_batch("DROP INDEX ix_photos_best; PRAGMA user_version = 2;")
            .unwrap();
        let count: i64 = open(&app)
            .unwrap()
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE name = 'ix_photos_best'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn forget_drops_one_format_or_a_whole_book() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("app.db");
        let conn = open(&app).unwrap();
        for (book, format) in [(1, "pdf"), (1, "epub"), (2, "pdf")] {
            insert(&conn, book, format);
        }
        drop(conn);
        // Deleting a book's EPUB keeps its PDF photographs.
        forget(&app, 1, Some("EPUB"));
        let conn = open(&app).unwrap();
        assert_eq!(remaining(&conn), vec![(1, "pdf".into()), (2, "pdf".into())]);
        drop(conn);
        forget(&app, 1, None);
        let conn = open(&app).unwrap();
        assert_eq!(remaining(&conn), vec![(2, "pdf".into())]);
        let scans: i64 = conn
            .query_row("SELECT count(*) FROM scans", [], |row| row.get(0))
            .unwrap();
        assert_eq!(scans, 1);
    }

    #[test]
    fn a_first_release_file_keeps_its_photo_ids_when_it_is_upgraded() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("app.db");
        {
            let old = Connection::open(path(&app)).unwrap();
            old.execute_batch(
                "CREATE TABLE scans (book INTEGER PRIMARY KEY, source TEXT NOT NULL, done INTEGER NOT NULL, pages INTEGER NOT NULL);
                 CREATE TABLE photos (id INTEGER PRIMARY KEY AUTOINCREMENT, book INTEGER NOT NULL, page INTEGER NOT NULL,
                    width INTEGER NOT NULL, height INTEGER NOT NULL, score REAL NOT NULL, image BLOB NOT NULL);
                 CREATE INDEX ix_photos_book ON photos (book, page);
                 INSERT INTO scans VALUES (7, 'src', 4, 4);
                 INSERT INTO photos (id, book, page, width, height, score, image) VALUES (3, 7, 2, 30, 20, 0.8, x'0102');
                 INSERT INTO photos (id, book, page, width, height, score, image) VALUES (9, 7, 4, 31, 21, 0.7, x'0304');",
            )
            .unwrap();
        }
        let conn = open(&app).unwrap();
        let rows: Vec<(i64, String, i64, Option<f64>, String, Vec<u8>)> = conn
            .prepare("SELECT id, format, page, score, alt, image FROM photos ORDER BY id")
            .unwrap()
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            })
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            rows[0],
            (3, "pdf".into(), 2, Some(0.8), String::new(), vec![1, 2])
        );
        assert_eq!(rows[1].0, 9);
        let scan: (String, i64) = conn
            .query_row("SELECT format, done FROM scans WHERE book = 7", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .unwrap();
        assert_eq!(scan, ("pdf".into(), 4));
        // The next photo continues after the highest old id, and a second open changes nothing.
        insert(&conn, 7, "epub");
        let newest: i64 = conn
            .query_row("SELECT max(id) FROM photos", [], |row| row.get(0))
            .unwrap();
        assert!(newest > 9);
        drop(conn);
        assert_eq!(remaining(&open(&app).unwrap()).len(), 3);
    }

    fn webp(width: u32, height: u32) -> Vec<u8> {
        let rgb = image::RgbImage::new(width, height);
        crate::rasters::webp(&rgb, width, height, WEBP_QUALITY)
            .unwrap()
            .to_vec()
    }

    #[test]
    fn a_thumbnail_keeps_the_aspect_and_stays_within_the_edge() {
        let cache = tempfile::tempdir().unwrap();
        for (edge, expected) in [(THUMB_EDGE, (480, 240)), (MEDIUM_EDGE, (960, 480))] {
            let file = cache.path().join(format!("{edge}.webp"));
            let made = thumbnail(&file, &webp(1200, 600), edge).unwrap();
            assert_eq!(&made[8..12], b"WEBP");
            assert_eq!(image::image_dimensions(&file).unwrap(), expected);
            assert_eq!(std::fs::read(&file).unwrap(), made);
        }
    }

    #[tokio::test]
    async fn without_a_free_slot_only_cached_queries_are_answered() {
        static NONE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(0);
        let dir = tempfile::tempdir().unwrap();
        let state = Arc::new(AppState::new(dir.path().join("app.db"), 1));
        state
            .gallery_cache
            .insert("hit".into(), bytes::Bytes::from_static(b"{}"));
        let query = || -> Result<i64, ()> { panic!("no slot, no query") };
        let hit = cached(state.clone(), "hit".into(), &NONE, query).await;
        assert_eq!(hit.status(), StatusCode::OK);
        let busy = cached(state, "miss".into(), &NONE, query).await;
        assert_eq!(busy.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(busy.headers()[header::CACHE_CONTROL], "no-store");
        assert!(busy.headers().contains_key(header::RETRY_AFTER));
    }

    #[test]
    fn response_cache_expires_and_enforces_count_and_byte_limits() {
        let cache = ResponseCache::new(Duration::from_millis(20), 2, 8);
        cache.insert("a".into(), bytes::Bytes::from_static(b"one"));
        assert_eq!(cache.get("a"), Some(bytes::Bytes::from_static(b"one")));
        cache.insert("b".into(), bytes::Bytes::from_static(b"two"));
        cache.insert("c".into(), bytes::Bytes::from_static(b"six"));
        assert!(cache.get("a").is_none(), "oldest entry should be evicted");
        assert_eq!(cache.get("b"), Some(bytes::Bytes::from_static(b"two")));
        // A single response larger than the byte budget is not cached; smaller ones evict until they fit.
        let tiny = ResponseCache::new(Duration::from_secs(60), 10, 3);
        tiny.insert("large".into(), bytes::Bytes::from_static(b"1234"));
        assert!(tiny.get("large").is_none());
        tiny.insert("one".into(), bytes::Bytes::from_static(b"123"));
        tiny.insert("two".into(), bytes::Bytes::from_static(b"12"));
        assert!(tiny.get("one").is_none(), "byte budget should evict");
        assert_eq!(tiny.get("two"), Some(bytes::Bytes::from_static(b"12")));
        std::thread::sleep(Duration::from_millis(25));
        assert!(cache.get("b").is_none(), "entries expire");
    }
}
