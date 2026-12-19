//! Galeri: the photographs found on the pages of the library's PDFs.
//!
//! A scan (`gallery_scan`, the queue job below or `taratsa_backend gallery-scan`) renders PDF pages, runs the
//! RF-DETR newspaper photo detector on them and keeps each detected photo as a lossy WebP (quality 80, the same as the
//! cover thumbnails) in its own SQLite file
//! (`gallery.db` beside `app.db`). It is derived data like the OCR cache: nothing here is written to `library/`, and
//! deleting `gallery.db` only costs a rescan. The public routes below serve it to the anonymous visitor under the same
//! visibility rule as every other public listing (guest language and tag filters).

use crate::AppState;
use crate::jobs::{Ctx, Job};
use axum::Router;
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::json;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// Photographs per page of `GET /api/gallery`.
pub const PAGE_SIZE: i64 = 24;
/// Longest side of the grid thumbnail (`?size=sm`).
const THUMB_EDGE: u32 = 480;
const JOB_NAME: &str = "Photo Gallery Scan";

const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS scans (
    book INTEGER PRIMARY KEY,
    source TEXT NOT NULL,
    done INTEGER NOT NULL,
    pages INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS photos (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    book INTEGER NOT NULL,
    page INTEGER NOT NULL,
    width INTEGER NOT NULL,
    height INTEGER NOT NULL,
    score REAL NOT NULL,
    image BLOB NOT NULL
);
CREATE INDEX IF NOT EXISTS ix_photos_book ON photos (book, page);";

pub fn path(app_db: &Path) -> PathBuf {
    app_db.parent().unwrap_or(Path::new(".")).join("gallery.db")
}

/// The scan store, created on first use.
pub fn open(app_db: &Path) -> rusqlite::Result<Connection> {
    let conn = Connection::open(path(app_db))?;
    conn.busy_timeout(Duration::from_secs(30))?;
    // WAL so the public routes keep reading while a scan commits page by page.
    conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;")?;
    conn.execute_batch(SCHEMA)?;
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

/// Drop everything stored for a book (deleted from the library).
pub fn forget(app_db: &Path, book: i64) {
    if !path(app_db).exists() {
        return;
    }
    let result = open(app_db).and_then(|mut conn| {
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM photos WHERE book = ?1", [book])?;
        tx.execute("DELETE FROM scans WHERE book = ?1", [book])?;
        tx.commit()
    });
    if let Err(error) = result {
        tracing::warn!(book, %error, "cannot drop gallery photos of a deleted book");
    }
}

/// Remove the photos of books that no longer have a PDF (a deleted book or format that bypassed `forget`).
pub fn prune(app_db: &Path, metadata_db: &Path) -> Result<usize, String> {
    let live: std::collections::HashSet<i64> = {
        let conn = crate::settings::open_read_only(metadata_db).map_err(|e| e.to_string())?;
        let mut statement = conn
            .prepare("SELECT book FROM data WHERE upper(format) = 'PDF'")
            .map_err(|e| e.to_string())?;
        statement
            .query_map([], |row| row.get::<_, i64>(0))
            .map_err(|e| e.to_string())?
            .collect::<Result<_, _>>()
            .map_err(|e| e.to_string())?
    };
    let mut conn = open(app_db).map_err(|e| e.to_string())?;
    let stale: Vec<i64> = {
        let mut statement = conn
            .prepare("SELECT book FROM scans")
            .map_err(|e| e.to_string())?;
        statement
            .query_map([], |row| row.get::<_, i64>(0))
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?
            .into_iter()
            .filter(|book| !live.contains(book))
            .collect()
    };
    let tx = conn.transaction().map_err(|e| e.to_string())?;
    for book in &stale {
        tx.execute("DELETE FROM photos WHERE book = ?1", [book])
            .map_err(|e| e.to_string())?;
        tx.execute("DELETE FROM scans WHERE book = ?1", [book])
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

    fn run(self: Box<Self>, ctx: &Ctx) -> Result<(), String> {
        let removed = prune(&self.app_db, &self.settings.metadata_db())?;
        let summary = crate::gallery_scan::scan(
            &self.app_db,
            &self.settings,
            self.book,
            self.limit,
            |fraction, message| {
                ctx.progress(fraction);
                ctx.message(message);
            },
            || ctx.cancelled(),
        )
        .map_err(|error| format!("{error:#}"))?;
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
    use crate::analysis_job::{authorize, json_response};
    let (parts, body) = request.into_parts();
    let body = axum::body::to_bytes(body, 1024 * 1024)
        .await
        .unwrap_or_default();
    let admin = match authorize(&state, &parts.headers, &body, parts.uri.path()).await {
        Ok(admin) => admin,
        Err(response) => return *response,
    };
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
        Some(&admin.name),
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
        "score": row.get::<_, f64>(6)?,
    }))
}

const SELECT: &str = "SELECT p.id, p.book, b.title, p.page, p.width, p.height, p.score
    FROM main.photos p JOIN calibre.books b ON b.id = p.book";

fn json_ok(value: serde_json::Value) -> Response {
    let mut response = (StatusCode::OK, value.to_string()).into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    // Short: a scan adds photographs while visitors look.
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
    let app_db = state.app_db.clone();
    let result = tokio::task::spawn_blocking(move || -> rusqlite::Result<serde_json::Value> {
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
        let total: i64 = conn.query_row(
            &format!("SELECT count(*) FROM main.photos p JOIN calibre.books b ON b.id = p.book WHERE 1 = 1{}", filter),
            rusqlite::params_from_iter(values.iter()),
            |row| row.get(0),
        )?;
        let mut params: Vec<rusqlite::types::Value> = values;
        params.push(PAGE_SIZE.into());
        params.push(((page - 1).saturating_mul(PAGE_SIZE)).into());
        let mut statement = conn.prepare(&format!(
            "{SELECT} WHERE 1 = 1{filter} ORDER BY p.book DESC, p.page, p.id LIMIT ? OFFSET ?"
        ))?;
        let items = statement
            .query_map(rusqlite::params_from_iter(params.iter()), photo_json)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(json!({"total": total, "items": items}))
    })
    .await;
    match result {
        Ok(Ok(value)) => json_ok(value),
        _ => plain(StatusCode::SERVICE_UNAVAILABLE, "unavailable"),
    }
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
) -> Response {
    let (settings, filter, values) = match guest(&state).await {
        Ok(value) => value,
        Err(response) => return response,
    };
    let small = query.get("size").is_some_and(|size| size == "sm");
    let app_db = state.app_db.clone();
    let cache = state.cache_directory.join("gallery");
    let result = tokio::task::spawn_blocking(move || -> Result<Option<Vec<u8>>, String> {
        let Some(conn) = reader(&app_db, &settings.metadata_db()).map_err(|e| e.to_string())? else {
            return Ok(None);
        };
        let mut params: Vec<rusqlite::types::Value> = vec![id.into()];
        params.extend(values);
        let bytes: Option<Vec<u8>> = conn
            .query_row(
                &format!(
                    "SELECT p.image FROM main.photos p JOIN calibre.books b ON b.id = p.book WHERE p.id = ?{filter} LIMIT 1"
                ),
                rusqlite::params_from_iter(params.iter()),
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        match bytes {
            Some(bytes) if small => thumbnail(&cache, id, &bytes).map(Some),
            other => Ok(other),
        }
    })
    .await;
    match result {
        Ok(Ok(Some(bytes))) => {
            let mut response = (StatusCode::OK, bytes).into_response();
            let headers = response.headers_mut();
            headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("image/webp"));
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
        Ok(Ok(None)) => plain(StatusCode::NOT_FOUND, "not found"),
        _ => plain(StatusCode::SERVICE_UNAVAILABLE, "unavailable"),
    }
}

/// A crop no larger than [`THUMB_EDGE`] on its longest side, cached on disk (`<cache>/gallery/<id>-sm.webp`): ImageMagick
/// re-encodes it once, because the `image` crate's WebP encoder is lossless only and would make a thumbnail bigger than
/// the stored lossy crop. A stored crop already within the edge is served as it is.
fn thumbnail(cache: &Path, id: i64, bytes: &[u8]) -> Result<Vec<u8>, String> {
    let (width, height) = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|error| error.to_string())?
        .into_dimensions()
        .map_err(|error| error.to_string())?;
    if width.max(height) <= THUMB_EDGE {
        return Ok(bytes.to_vec());
    }
    let file = cache.join(format!("{id}-sm.webp"));
    if let Ok(cached) = std::fs::read(&file) {
        return Ok(cached);
    }
    let made = resize_webp(bytes)?;
    // A failed cache write only costs the next request another resize.
    if std::fs::create_dir_all(cache).is_ok() {
        let temporary = file.with_extension(format!("{}.tmp", uuid::Uuid::new_v4().simple()));
        if std::fs::write(&temporary, &made).is_ok() && std::fs::rename(&temporary, &file).is_err()
        {
            let _ = std::fs::remove_file(&temporary);
        }
    }
    Ok(made)
}

/// `convert webp:- -resize 480x480> ... webp:-`, the stored WebP in and the thumbnail out.
fn resize_webp(bytes: &[u8]) -> Result<Vec<u8>, String> {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let mut child = Command::new("convert")
        .args(["webp:-", "-filter", "Lanczos", "-resize"])
        .arg(format!("{THUMB_EDGE}x{THUMB_EDGE}>"))
        .args([
            "-colorspace",
            "sRGB",
            "-quality",
            crate::thumbnail_job::WEBP_QUALITY,
            "webp:-",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("convert: {error}"))?;
    let mut stdin = child.stdin.take().ok_or("convert: no stdin")?;
    let input = bytes.to_vec();
    // The writer runs on its own thread so a full output pipe cannot deadlock against a full input pipe.
    let writer = std::thread::spawn(move || stdin.write_all(&input));
    let output = child
        .wait_with_output()
        .map_err(|error| error.to_string())?;
    let _ = writer.join();
    if !output.status.success() || output.stdout.len() < 12 || &output.stdout[8..12] != b"WEBP" {
        return Err("convert did not produce a WebP".to_owned());
    }
    Ok(output.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_store_has_the_scan_schema_and_forget_drops_one_book() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("app.db");
        let conn = open(&app).unwrap();
        for book in [1, 2] {
            conn.execute("INSERT INTO scans VALUES (?1, 's', 1, 3)", [book])
                .unwrap();
            conn.execute(
                "INSERT INTO photos (book, page, width, height, score, image) VALUES (?1, 1, 10, 10, 0.9, x'00')",
                [book],
            )
            .unwrap();
        }
        drop(conn);
        forget(&app, 1);
        let conn = open(&app).unwrap();
        let left: Vec<i64> = conn
            .prepare("SELECT book FROM photos")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(left, vec![2]);
        let scans: i64 = conn
            .query_row("SELECT count(*) FROM scans", [], |row| row.get(0))
            .unwrap();
        assert_eq!(scans, 1);
    }

    fn webp(width: u32, height: u32) -> Vec<u8> {
        use std::io::Write;
        use std::process::{Command, Stdio};
        let mut child = Command::new("convert")
            .args([
                "-size",
                &format!("{width}x{height}"),
                "gradient:red-blue",
                "-quality",
                "80",
                "webp:-",
            ])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut out = Vec::new();
        std::io::Read::read_to_end(child.stdout.as_mut().unwrap(), &mut out).unwrap();
        child.wait().unwrap();
        let _ = std::io::stdout().flush();
        out
    }

    #[test]
    fn a_thumbnail_keeps_the_aspect_stays_within_the_edge_and_is_cached() {
        let cache = tempfile::tempdir().unwrap();
        let big = webp(1200, 600);
        let small = thumbnail(cache.path(), 5, &big).unwrap();
        assert_eq!(&small[8..12], b"WEBP");
        let (w, h) = image::ImageReader::new(std::io::Cursor::new(&small))
            .with_guessed_format()
            .unwrap()
            .into_dimensions()
            .unwrap();
        assert_eq!((w, h), (480, 240));
        assert!(cache.path().join("5-sm.webp").is_file());
        // A second call is answered from the file, whatever bytes it is given.
        assert_eq!(thumbnail(cache.path(), 5, &big).unwrap(), small);
        // A crop within the edge is served untouched and nothing is cached for it.
        let tiny = webp(100, 50);
        assert_eq!(thumbnail(cache.path(), 6, &tiny).unwrap(), tiny);
        assert!(!cache.path().join("6-sm.webp").exists());
    }
}
