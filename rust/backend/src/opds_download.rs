//! `GET /opds/download/<id>/<format>/`: the anonymous OPDS acquisition link. Port of `opds_download_link` +
//! `get_download_link(count=True)` + `do_download_file` (`cps/opds.py`, `cps/helper.py`) for the guest.
//!
//! Unlike `/download` it does not redirect: it streams the book itself, as a fresh `calibredb export` when metadata
//! embedding is on (the same Calibre command Flask runs, through `export.rs`), and counts the download for user 0.
//! Everything that needs an identity (cookies, `Authorization`, reverse-proxy login, a library that is not open to the
//! guest, a guest without the download role), Kobo clients, `kepub`, Google Drive, any 404 and any error is proxied to
//! Flask unchanged. A request is counted only once Rust has a successful response, so a proxied one is never counted
//! twice.
//!
//! Known differences from Flask: no `Set-Cookie` (Flask opens an anonymous session for the guest; an OPDS client has no
//! use for it) and an opaque `ETag` (werkzeug's includes the random staged file name of an export, so it never matched
//! between two requests anyway).

use crate::download::{increment, track};
use crate::opds_guard::{self, BasicOutcome};
use crate::{
    AppState, export, export_cache, filename, library, mime, plain, session, settings, signing,
};
use axum::Router;
use axum::body::Body;
use axum::extract::{OriginalUri, Path, State};
use axum::http::{HeaderValue, Request, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use chrono::Utc;
use std::path::PathBuf;
use std::sync::Arc;
use tower::ServiceExt;
use tower_http::services::ServeFile;

pub fn routes() -> Router<Arc<AppState>> {
    Router::new().route(
        "/opds/download/{book_id}/{book_format}/",
        get(handle).head(handle).fallback(other_method),
    )
}

async fn other_method() -> Response {
    plain::method_not_allowed("GET, HEAD, OPTIONS")
}
async fn handle(
    State(state): State<Arc<AppState>>,
    Path((book_id, book_format)): Path<(String, String)>,
    OriginalUri(uri): OriginalUri,
    request: Request<Body>,
) -> Response {
    let headers = request.headers().clone();
    let settings = match state.settings().await {
        Ok(settings) => settings,
        Err(error) => {
            tracing::error!("opds download settings unavailable: {error}");
            return plain::internal_error();
        }
    };
    let (access, signed_in) = match opds_guard::basic_identity(&state, &headers).await {
        BasicOutcome::User(access) => (access, true),
        BasicOutcome::Invalid => return plain::basic_challenge(),
        BasicOutcome::TwoFactor(response) => return response,
        BasicOutcome::Absent => match session::identify(&state, &settings, &headers).await {
            Ok(session::Who::User(access)) => (access, true),
            Ok(session::Who::Anonymous(access)) => (access, false),
            Err(_) => {
                let app_db = state.app_db.clone();
                match tokio::task::spawn_blocking(move || settings::load_guest_access(&app_db))
                    .await
                {
                    Ok(Ok(access)) => (access, false),
                    _ => return plain::internal_error(),
                }
            }
        },
    };
    if !signed_in && !settings.anonymous_browse {
        return plain::basic_challenge();
    }
    if settings.reverse_proxy_login
        || settings.use_google_drive
        || settings.restricted_column != 0
        || settings.custom_columns
    {
        return plain::not_supported("This library setting is not supported\n");
    }
    let Some(book_id) = numeric_id(&book_id) else {
        return plain::not_found();
    };
    match crate::show::archived(&state, access.id, book_id).await {
        Some(false) => {}
        Some(true) => return plain::not_found(),
        None => return plain::internal_error(),
    }

    // `book_format.lower()`, then `book_format.split(".")[0]`; this public build stores EPUB and PDF only.
    let book_format = book_format
        .to_lowercase()
        .split('.')
        .next()
        .unwrap_or("")
        .to_owned();
    if book_format == "kepub" {
        return plain::not_supported("Kepub downloads are not supported\n");
    }
    if !matches!(book_format.as_str(), "epub" | "pdf") {
        return plain::not_found();
    }
    let metadata_db = settings.metadata_db();
    let (language, denied, allowed) = (
        access.language.clone(),
        access.denied.clone(),
        access.allowed.clone(),
    );
    let lookup_format = book_format.clone();
    let found = tokio::task::spawn_blocking(move || {
        library::find_visible_format(
            &metadata_db,
            book_id,
            &lookup_format,
            &language,
            &denied,
            &allowed,
        )
    })
    .await;
    let record = match found {
        Ok(Ok(Some(record))) => record,
        Ok(Ok(None)) => return plain::not_found(),
        Ok(Err(error)) => {
            tracing::error!("opds download metadata query failed: {error}");
            return plain::internal_error();
        }
        Err(error) => {
            tracing::error!("opds download metadata task failed: {error}");
            return plain::internal_error();
        }
    };
    let disk = settings
        .book_path()
        .join(&record.book_path)
        .join(format!("{}.{book_format}", record.name));
    if !disk.is_file() {
        return plain::not_found();
    }
    let Some(disposition) = filename::content_disposition(
        record.title.as_deref(),
        record.first_author.as_deref(),
        &book_format,
        settings.unicode_filename,
    ) else {
        return plain::not_found();
    };

    // With embedded metadata the file is a fresh export, cached per immutable (book, version, format).
    let mut staged = None;
    let mut path: PathBuf = disk;
    let cache_root = state.cache_directory.join("exports");
    let cache_version = signing::version(record.last_modified.as_deref(), record.size).ok();
    let cached = cache_version
        .as_deref()
        .and_then(|version| export_cache::lookup(&cache_root, book_id, &book_format, version));
    if let Some(cached) = cached {
        path = cached;
    } else if settings.embed_metadata
        && let Some(dir) = settings.binaries_dir.as_deref()
    {
        let calibredb = std::path::Path::new(dir).join("calibredb");
        let permit = state
            .exports
            .acquire()
            .await
            .expect("the export semaphore is never closed");
        let cached = cache_version
            .as_deref()
            .and_then(|version| export_cache::lookup(&cache_root, book_id, &book_format, version));
        if let Some(cached) = cached {
            path = cached;
        } else {
            let metadata_db = settings.calibre_split.then(|| settings.metadata_db());
            match export::export(export::Request {
                calibredb: &calibredb,
                library: settings.book_path(),
                metadata_db: metadata_db.as_deref(),
                book_id,
                book_format: &book_format,
            })
            .await
            {
                export::Outcome::Staged(file) => {
                    let stored = match cache_version.as_deref() {
                        Some(version) => {
                            export_cache::store(
                                &cache_root,
                                book_id,
                                &book_format,
                                version,
                                &file.path,
                            )
                            .await
                        }
                        None => None,
                    };
                    match stored {
                        Some(cached) => {
                            path = cached;
                            file.remove();
                        }
                        None => {
                            path = file.path.clone();
                            staged = Some(file);
                        }
                    }
                }
                export::Outcome::Busy => {
                    drop(permit);
                    return busy_response();
                }
                // Flask serves the stored file when an export fails for another reason.
                export::Outcome::Failed => {}
            }
        }
        drop(permit);
    }

    let mut response = match ServeFile::new(&path).oneshot(request).await {
        Ok(response) => response.map(Body::new),
        Err(error) => match error {},
    };
    // The open handle outlives the unlink, so the staged copy can go as soon as the response exists.
    if let Some(staged) = staged {
        staged.remove();
    }
    let status = response.status();
    if status == StatusCode::RANGE_NOT_SATISFIABLE {
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        return response;
    }
    if status == StatusCode::NOT_FOUND {
        return plain::not_found();
    }
    if !(status.is_success() || status == StatusCode::NOT_MODIFIED) {
        tracing::error!("opds download file response: {status}");
        return plain::internal_error();
    }

    let out = response.headers_mut();
    out.insert(header::VARY, HeaderValue::from_static("Cookie"));
    out.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    if status != StatusCode::NOT_MODIFIED {
        out.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static(mime::for_format(&book_format)),
        );
    }
    if let Ok(value) = HeaderValue::from_str(&disposition) {
        out.insert(header::CONTENT_DISPOSITION, value);
    }

    let user_id = if signed_in && access.role & (1 << 5) == 0 {
        access.id
    } else {
        0
    };
    let counter_db = state.app_db.clone();
    match tokio::task::spawn_blocking(move || increment(&counter_db, book_id, user_id, Utc::now()))
        .await
    {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            tracing::warn!("Unable to increment download counter for book {book_id}: {error}")
        }
        Err(error) => tracing::warn!("download counter task failed: {error}"),
    }
    let user_name = if user_id == 0 {
        settings.guest_name.clone()
    } else {
        format!("user {user_id}")
    };
    track(
        &state,
        &user_name,
        &record.name,
        &book_format,
        &uri,
        &headers,
    );
    response
}

fn numeric_id(text: &str) -> Option<i64> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse::<i64>().ok()
}

fn busy_response() -> Response {
    let mut response = (StatusCode::SERVICE_UNAVAILABLE, "Service Unavailable\n").into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(header::RETRY_AFTER, HeaderValue::from_static("5"));
    response
}
