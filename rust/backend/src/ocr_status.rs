//! Two read-only OCR routes for the anonymous visitor, answered only when the text is already cached:
//! `GET /api/read/<id>/ocr/status[/<fmt>]` and `GET /api/read/<id>/ocr[/<fmt>]` (the cached document).
//!
//! Flask answers the status as `{"available": true, "state": null}` and the document as a small `jsonify` object as
//! soon as the OCR cache file exists and is `ready`; a miss asks the in-memory job queue (`ocr_job`) or answers 202.
//! Rust answers all of it. Identity follows the product boundary: a cookie that does not verify is the anonymous
//! visitor (as in Flask), `Authorization` is ignored (these routes never read it), reverse-proxy login, a restricted
//! custom column and Google Drive are answered 501, and a missing book (including one the identity archived) is a
//! plain 404.
//!
//! The cache file name is `<book id>-<sha256 of the request>.json`, where the request is
//! `json.dumps({version, book_id, format, name, size, mtime_ns, extract_version|layout_version}, sort_keys=True,
//! separators=(",", ":"))` (`cps/ocr_service._cache_details`). `build.rs` reads the version numbers from that file.

use crate::ocr_extract::{self, OcrError};
use crate::{AppState, library, ocr_job, pyjson};
use axum::Router;
use axum::extract::{OriginalUri, Path, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path as FsPath, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

/// The OCR cache key versions: the single definition (the Flask `ocr_service.py` they were read from is gone). A bump
/// changes every cache file name, so old files are ignored and a book is extracted again; bump the one the change
/// touches: `CACHE_VERSION` for the key layout, `EPUB_EXTRACT_VERSION` for EPUB extraction, `PDF_LAYOUT_VERSION` for PDFs.
pub(crate) const CACHE_VERSION: u32 = 6;
pub(crate) const EPUB_EXTRACT_VERSION: u32 = 5;
pub(crate) const PDF_LAYOUT_VERSION: u32 = 2;

#[derive(Clone, Copy)]
enum Body {
    Status,
    Document,
}

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route(
            "/api/read/{book_id}/ocr/status",
            get(status).fallback(other_method),
        )
        .route(
            "/api/read/{book_id}/ocr/status/",
            get(status).fallback(other_method),
        )
        .route(
            "/api/read/{book_id}/ocr/status/{format}",
            get(status_format).fallback(other_method),
        )
        .route(
            "/api/read/{book_id}/ocr/status/{format}/",
            get(status_format).fallback(other_method),
        )
        .route(
            "/api/read/{book_id}/ocr",
            get(document).fallback(other_method),
        )
        .route(
            "/api/read/{book_id}/ocr/{format}",
            get(document_format)
                .post(queue_format)
                .fallback(other_method),
        )
}

/// Everything this module has no handler for. An anonymous POST (no cookie, no credential header, no reverse-proxy
/// login) is answered 501 here: queuing OCR work is not a public feature. Any other method is `405 Method Not
/// Allowed` (the routes there accept GET, and POST with a format only); without a fallback axum would answer its own
/// 405 without the `Allow` header the OCR button's error path ignores anyway.
async fn other_method(
    State(state): State<Arc<AppState>>,
    request: axum::extract::Request,
) -> Response {
    let (parts, _body) = request.into_parts();
    if parts.method == Method::POST
        && !parts.headers.contains_key(header::COOKIE)
        && !parts.headers.contains_key(header::AUTHORIZATION)
        && matches!(state.settings().await, Ok(settings) if !settings.reverse_proxy_login)
    {
        return not_implemented();
    }
    let mut response = (StatusCode::METHOD_NOT_ALLOWED, "Method Not Allowed\n").into_response();
    response.headers_mut().insert(
        header::ALLOW,
        HeaderValue::from_static("GET, HEAD, OPTIONS"),
    );
    response
}

fn not_implemented() -> Response {
    let mut response = (
        StatusCode::NOT_IMPLEMENTED,
        "{\"error\":\"OCR is not available\"}\n",
    )
        .into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

async fn status(
    state: State<Arc<AppState>>,
    Path(book_id): Path<String>,
    uri: OriginalUri,
    method: Method,
    headers: HeaderMap,
) -> Response {
    answer(
        state.0,
        book_id,
        "pdf".to_owned(),
        Body::Status,
        uri,
        method,
        headers,
    )
    .await
}

async fn status_format(
    state: State<Arc<AppState>>,
    Path((book_id, format)): Path<(String, String)>,
    uri: OriginalUri,
    method: Method,
    headers: HeaderMap,
) -> Response {
    answer(state.0, book_id, format, Body::Status, uri, method, headers).await
}

async fn document(
    state: State<Arc<AppState>>,
    Path(book_id): Path<String>,
    uri: OriginalUri,
    method: Method,
    headers: HeaderMap,
) -> Response {
    answer(
        state.0,
        book_id,
        "pdf".to_owned(),
        Body::Document,
        uri,
        method,
        headers,
    )
    .await
}

async fn queue_format(
    state: State<Arc<AppState>>,
    Path((book_id, format)): Path<(String, String)>,
    uri: OriginalUri,
    method: Method,
    headers: HeaderMap,
) -> Response {
    answer(
        state.0,
        book_id,
        format,
        Body::Document,
        uri,
        method,
        headers,
    )
    .await
}

async fn document_format(
    state: State<Arc<AppState>>,
    Path((book_id, format)): Path<(String, String)>,
    uri: OriginalUri,
    method: Method,
    headers: HeaderMap,
) -> Response {
    answer(
        state.0,
        book_id,
        format,
        Body::Document,
        uri,
        method,
        headers,
    )
    .await
}

/// The JSON bodies of `cps/web.py`'s OCR routes (`jsonify`: sorted keys, compact, trailing newline).
fn json_body(status: StatusCode, content: &str, cache_control: Option<&'static str>) -> Response {
    let mut response = (status, format!("{content}\n")).into_response();
    let out = response.headers_mut();
    out.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    out.insert(header::VARY, HeaderValue::from_static("Cookie"));
    if let Some(value) = cache_control {
        out.insert(header::CACHE_CONTROL, HeaderValue::from_static(value));
    }
    response
}

/// Did this identity archive the book? (`common_filters`' `ArchivedBook` clause.)
fn archived(app_db: &FsPath, user_id: i64, book_id: i64) -> rusqlite::Result<bool> {
    let conn = crate::settings::open_read_only(app_db)?;
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM archived_book WHERE user_id = ?1 AND book_id = ?2 AND is_archived)",
        [user_id, book_id],
        |row| row.get(0),
    )
}

/// A library setting this build does not serve (reverse-proxy login, restricted custom column, Google Drive).
fn not_supported() -> Response {
    let mut response = (
        StatusCode::NOT_IMPLEMENTED,
        "{\"error\":\"This library configuration is not supported\"}\n",
    )
        .into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn unavailable() -> Response {
    let mut response = (
        StatusCode::SERVICE_UNAVAILABLE,
        "{\"error\":\"OCR is not available\"}\n",
    )
        .into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn not_found() -> Response {
    let mut response = (StatusCode::NOT_FOUND, "Not Found\n").into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response
}

const NO_STORE: Option<&str> = Some("private, no-store");
const UNAVAILABLE_BODY: &str = "{\"error\":\"OCR is not available for this document.\"}";
const QUEUE_FULL_BODY: &str =
    "{\"error\":\"Too many documents are being processed. Try again in a few minutes.\"}";

fn state_json(state: Option<serde_json::Value>) -> String {
    state.map_or_else(|| "null".to_owned(), |value| value.to_string())
}

/// `read_book_ocr_status`, after the book and format were found.
fn status_response(
    config: &ocr_extract::Config,
    book: &ocr_extract::Book,
    format: &str,
) -> Response {
    match ocr_extract::book_ocr_available(config, book, format) {
        Ok(true) => json_body(StatusCode::OK, "{\"available\":true,\"state\":null}", None),
        Ok(false) => {
            let state = ocr_job::job_state(book.id, format);
            json_body(
                StatusCode::OK,
                &format!("{{\"available\":false,\"state\":{}}}", state_json(state)),
                None,
            )
        }
        Err(OcrError::NotFound(_) | OcrError::NoText(_)) => not_found(),
        Err(error) => {
            tracing::error!("OCR unavailable for book {}: {error}", book.id);
            json_body(StatusCode::OK, "{\"available\":false}", None)
        }
    }
}

/// `read_book_ocr_api`: the cached document; never runs TurboOCR. A PDF miss is 202 with the job state.
fn document_response(
    config: &ocr_extract::Config,
    book: &ocr_extract::Book,
    title: &str,
    format: &str,
) -> Response {
    match ocr_extract::extract_book_ocr(config, book, format, None, false) {
        Ok(document) => json_body(
            StatusCode::OK,
            &format!(
                "{{\"book\":{{\"id\":{},\"title\":{}}},\"document\":{{\"markdown_html\":{},\"page_count\":{},\"pages_routed_to_ocr\":{},\"processing_time_ms\":{}}}}}",
                book.id,
                pyjson::dumps_string(title),
                pyjson::dumps_string(&document.markdown_html),
                document.page_count,
                document.pages_routed_to_ocr,
                document.processing_time_ms,
            ),
            NO_STORE,
        ),
        Err(OcrError::NotReady(_)) => {
            let state = ocr_job::job_state(book.id, format)
                .unwrap_or_else(|| serde_json::json!({"status": "idle"}));
            json_body(
                StatusCode::ACCEPTED,
                &format!("{{\"state\":{state}}}"),
                NO_STORE,
            )
        }
        Err(OcrError::NotFound(_) | OcrError::NoText(_)) => not_found(),
        Err(error) => {
            tracing::error!("OCR unavailable for book {}: {error}", book.id);
            if format.eq_ignore_ascii_case("epub") {
                // A corrupt EPUB will never yield text: a permanent 404, not a retryable 503 crawlers keep polling.
                not_found()
            } else {
                json_body(StatusCode::SERVICE_UNAVAILABLE, UNAVAILABLE_BODY, None)
            }
        }
    }
}

/// `queue_book_ocr_api`: queue OCR on the background worker; idempotent, returns at once.
fn queue_response(
    config: &ocr_extract::Config,
    book: &ocr_extract::Book,
    format: &str,
) -> Response {
    let queued = match ocr_extract::book_ocr_available(config, book, format) {
        Ok(true) => {
            return json_body(StatusCode::OK, "{\"state\":{\"status\":\"done\"}}", None);
        }
        Ok(false) => ocr_job::queue_book_ocr(config, book, format),
        Err(OcrError::NotFound(_) | OcrError::NoText(_)) => return not_found(),
        Err(error) => {
            tracing::error!("OCR unavailable for book {}: {error}", book.id);
            return json_body(StatusCode::SERVICE_UNAVAILABLE, UNAVAILABLE_BODY, None);
        }
    };
    match queued {
        Ok(state) => json_body(
            StatusCode::ACCEPTED,
            &format!("{{\"state\":{state}}}"),
            NO_STORE,
        ),
        Err(ocr_job::QueueFull) => json_body(StatusCode::TOO_MANY_REQUESTS, QUEUE_FULL_BODY, None),
    }
}

async fn answer(
    state: Arc<AppState>,
    book_id: String,
    format: String,
    body: Body,
    uri: OriginalUri,
    method: Method,
    headers: HeaderMap,
) -> Response {
    // Flask's `<int:book_id>` takes ASCII digits only, a trailing slash is a 404 there (the rules have none), and the
    // format must be `pdf` or `epub` once upper-cased (`_ocr_format`), so `PDF` is accepted too.
    let plain_digits = !book_id.is_empty() && book_id.bytes().all(|b| b.is_ascii_digit());
    let upper = format.to_ascii_uppercase();
    let bad_route = !(plain_digits && !uri.0.path().ends_with('/'));
    let Ok(book_id) = book_id.parse::<i64>() else {
        return not_found();
    };
    if bad_route || (upper != "PDF" && upper != "EPUB") {
        return not_found();
    }
    let posting = method == Method::POST;

    let settings = match state.settings().await {
        Ok(settings) => settings,
        Err(error) => {
            tracing::error!("OCR reader settings unavailable: {error}");
            return unavailable();
        }
    };
    // Inactive in production: refuse loudly instead of answering with the wrong rules.
    if settings.reverse_proxy_login || settings.restricted_column != 0 || settings.use_google_drive
    {
        return not_supported();
    }
    // A cookie that does not verify is the anonymous visitor, as in Flask. `Authorization` is not read by these routes.
    let (access, signed_in) = match crate::session::identify(&state, &settings, &headers).await {
        Ok(crate::session::Who::User(access)) => (access, true),
        Ok(crate::session::Who::Anonymous(access)) => (access, false),
        Err(_) => {
            let app_db = state.app_db.clone();
            match tokio::task::spawn_blocking(move || crate::settings::load_guest_access(&app_db))
                .await
            {
                Ok(Ok(access)) => (access, false),
                _ => return unavailable(),
            }
        }
    };
    if !signed_in && !settings.anonymous_browse {
        // `login_required_if_no_ano` redirects to the login page; this is a JSON API.
        return json_body(
            StatusCode::UNAUTHORIZED,
            "{\"error\":\"Login required\"}",
            Some("no-store"),
        );
    }
    if posting {
        // Queuing GPU work is not a public feature: only a signed-in reader may, and 10 per minute per client.
        if !signed_in {
            return not_implemented();
        }
        let client = crate::twofa::client_ip(&headers);
        if !state.limits.allow(
            &format!("ocr-queue:{client}"),
            10,
            std::time::Duration::from_secs(60),
        ) {
            let mut response = (
                StatusCode::TOO_MANY_REQUESTS,
                "{\"error\":\"10 per 1 minute\"}\n",
            )
                .into_response();
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            );
            return response;
        }
    }

    let config = ocr_extract::Config {
        library: settings.book_path().to_path_buf(),
        cache_dir: state.ocr_cache_directory.clone(),
        index_fulltext: true,
    };
    let metadata_db = settings.metadata_db();
    let app_db = state.app_db.clone();
    let kind = body;
    let lookup_format = upper;
    let found = tokio::task::spawn_blocking(move || {
        // `get_filtered_book` hides what this identity archived.
        match archived(&app_db, access.id, book_id) {
            Ok(false) => {}
            Ok(true) => return not_found(),
            Err(error) => {
                tracing::error!("OCR archive lookup failed: {error}");
                return unavailable();
            }
        }
        let Some(found) = library::find_visible_format(
            &metadata_db,
            book_id,
            &lookup_format,
            &access.language,
            &access.denied,
            &access.allowed,
        )
        .ok()
        .flatten() else {
            return not_found();
        };
        let book = ocr_extract::Book {
            id: book_id,
            path: found.book_path,
            name: found.name,
        };
        let title = found.title.unwrap_or_default();
        match (posting, kind) {
            (true, _) => queue_response(&config, &book, &lookup_format),
            (false, Body::Status) => status_response(&config, &book, &lookup_format),
            (false, Body::Document) => document_response(&config, &book, &title, &lookup_format),
        }
    })
    .await;
    found.unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

pub(crate) struct Ready {
    pub(crate) markdown_html: String,
    pub(crate) page_count: i64,
    pub(crate) pages_routed_to_ocr: i64,
    pub(crate) processing_time_ms: i64,
}

pub(crate) struct CacheKey<'a> {
    pub(crate) book_id: i64,
    pub(crate) format: &'a str,
    pub(crate) name: &'a str,
    pub(crate) size: u64,
    pub(crate) mtime_ns: u128,
}

pub(crate) fn mtime_ns(meta: &std::fs::Metadata) -> Option<u128> {
    let modified = meta.modified().ok()?;
    modified
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_nanos())
}

/// The cache file name `_cache_details` produces: `json.dumps(request, sort_keys=True, separators=(",", ":"))`, so
/// the keys are in alphabetical order and strings are Python-escaped.
pub(crate) fn cache_file_name(key: &CacheKey<'_>) -> String {
    let version_key = if key.format == "EPUB" {
        format!(
            "\"extract_version\":{EPUB_EXTRACT_VERSION},\"format\":{},",
            pyjson::dumps_string(key.format)
        )
    } else {
        format!(
            "\"format\":{},\"layout_version\":{PDF_LAYOUT_VERSION},",
            pyjson::dumps_string(key.format)
        )
    };
    // "book_id" < "extract_version" | "format" < "layout_version" < "mtime_ns" < "name" < "size" < "version"
    let fingerprint = format!(
        "{{\"book_id\":{},{version_key}\"mtime_ns\":{},\"name\":{},\"size\":{},\"version\":{CACHE_VERSION}}}",
        key.book_id,
        key.mtime_ns,
        pyjson::dumps_string(key.name),
        key.size,
    );
    let digest = Sha256::digest(fingerprint.as_bytes());
    format!("{}-{}.json", key.book_id, hex::encode(digest))
}

/// Verdicts of [`is_ready`], by cache file: `(mtime ns, size, ready)` of the bytes that were validated. Emptied when
/// full.
static READINESS: LazyLock<Mutex<HashMap<PathBuf, (u128, u64, bool)>>> =
    LazyLock::new(Mutex::default);
const READINESS_LIMIT: usize = 8192;

/// `load_ready(..).is_some()`, reading and parsing a cache file only when it is new or changed.
pub(crate) fn is_ready(directory: &FsPath, key: &CacheKey<'_>) -> bool {
    let Some(path) = crate::ocr_cache::locate(directory, &cache_file_name(key)) else {
        return false;
    };
    // Stat before reading: a replacement in between leaves an old stamp, which only costs one more validation.
    let Ok(meta) = std::fs::metadata(&path) else {
        return false;
    };
    let Some(modified) = mtime_ns(&meta) else {
        return false;
    };
    let stamp = (modified, meta.len());
    if let Some(&(modified, size, ready)) = READINESS.lock().expect("OCR readiness lock").get(&path)
        && (modified, size) == stamp
    {
        return ready;
    }
    // A failed read is not a verdict.
    let Ok(bytes) = crate::ocr_cache::read_bytes(&path) else {
        return false;
    };
    let ready = parse_ready(&bytes).is_some();
    let mut verdicts = READINESS.lock().expect("OCR readiness lock");
    if verdicts.len() >= READINESS_LIMIT {
        verdicts.clear();
    }
    verdicts.insert(path, (stamp.0, stamp.1, ready));
    ready
}

/// The `ready` result `_load_cache` accepts, with the four fields both bodies read, or `None` (a miss).
pub(crate) fn load_ready(directory: &FsPath, key: &CacheKey<'_>) -> Option<Ready> {
    parse_ready(&crate::ocr_cache::read_named(directory, &cache_file_name(key)).ok()?)
}

fn parse_ready(bytes: &[u8]) -> Option<Ready> {
    let value = serde_json::from_slice::<serde_json::Value>(bytes).ok()?;
    let result = &value["result"];
    if result["status"] != "ready" {
        return None;
    }
    let integer = |field: &str| {
        result[field]
            .as_i64()
            .or_else(|| result[field].as_u64().and_then(|v| i64::try_from(v).ok()))
    };
    Some(Ready {
        markdown_html: result["markdown_html"].as_str()?.to_owned(),
        page_count: integer("page_count")?,
        pages_routed_to_ocr: integer("pages_routed_to_ocr")?,
        processing_time_ms: integer("processing_time_ms")?,
    })
}

#[cfg(test)]
mod tests {
    use super::{CacheKey, cache_file_name, is_ready};

    #[test]
    fn a_readiness_verdict_lasts_until_the_cache_file_changes() {
        let dir = tempfile::tempdir().unwrap();
        let key = CacheKey {
            book_id: 7,
            format: "PDF",
            name: "n",
            size: 5,
            mtime_ns: 1,
        };
        let name = cache_file_name(&key);
        let path = dir.path().join(&name);
        let ready = r#"{"result":{"status":"ready","markdown_html":"x","page_count":1,"pages_routed_to_ocr":0,"processing_time_ms":0}}"#;
        assert!(!is_ready(dir.path(), &key));
        std::fs::write(&path, ready).unwrap();
        assert!(is_ready(dir.path(), &key));
        // Same size and time: the file is not read again.
        let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
        std::fs::write(&path, "!".repeat(ready.len())).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        assert!(is_ready(dir.path(), &key));
        std::fs::write(&path, "damaged").unwrap();
        assert!(!is_ready(dir.path(), &key));
        std::fs::remove_file(&path).unwrap();
        assert!(!is_ready(dir.path(), &key));
    }

    // Digests computed with CPython: json.dumps(request, sort_keys=True, separators=(",", ":")) then sha256.
    #[test]
    fn cache_names_match_python() {
        let epub = CacheKey {
            book_id: 7,
            format: "EPUB",
            name: "Café – 😀 \u{7f}",
            size: 123,
            mtime_ns: 1_700_000_000_123_456_789,
        };
        assert_eq!(
            cache_file_name(&epub),
            "7-88dc71b4143889c369c6ba3b367b339164a4038ca052925aaf46b388d6802707.json"
        );
        let pdf = CacheKey {
            book_id: 7,
            format: "PDF",
            name: "Plain name",
            size: 5,
            mtime_ns: 1,
        };
        assert_eq!(
            cache_file_name(&pdf),
            "7-f21b3a6766ebdd71c6d1da03465a2c9fcc6f845e73e3f256e13f29f9adf46a47.json"
        );
    }
}
