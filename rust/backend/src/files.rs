//! `GET /files/<id>/<format>/<version>/<sig>[/<anyname>]`: the immutable, CDN-cacheable copy of a book file.
//! Port of `get_signed_file` + `get_download_link(count=False)` in `cps/helper.py`.
//!
//! The signature is the authorization, so the response is the same for everyone and never counts a download.

use crate::plain;
use crate::{AppState, export, export_cache, filename, library, mime, signing};
use axum::Router;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Request, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use std::path::PathBuf;
use std::sync::Arc;
use tower::ServiceExt;
use tower_http::services::ServeFile;

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/files/{book_id}/{book_format}/{version}/{sig}", get(serve))
        .route(
            "/files/{book_id}/{book_format}/{version}/{sig}/{anyname}",
            get(serve_named),
        )
        .route("/files/{book_id}/{book_format}", get(serve_stable))
}
/// Search-engine crawlers get the stored bytes without the per-request `calibredb export`. That export is serialized
/// (one library lock) and takes seconds per file; crawler bursts were timing out in the export queue, so Googlebot
/// received 499s and could not index the files. Their responses are `no-store`, so the stored bytes never replace an
/// embedded-metadata copy in the CDN cache.
fn is_crawler(user_agent: &str) -> bool {
    let ua = user_agent.to_ascii_lowercase();
    [
        "googlebot",
        "bingbot",
        "duckduckbot",
        "yandexbot",
        "baiduspider",
        "applebot",
        "ahrefsbot",
        "semrushbot",
        "petalbot",
        "bytespider",
        "gptbot",
        "ccbot",
        "claudebot",
    ]
    .iter()
    .any(|name| ua.contains(name))
}

async fn serve_named(
    state: State<Arc<AppState>>,
    Path((book_id, book_format, version, sig, _anyname)): Path<(
        i64,
        String,
        String,
        String,
        String,
    )>,
    headers: HeaderMap,
    request: Request<Body>,
) -> Response {
    serve_inner(
        state.0,
        book_id,
        book_format,
        version,
        sig,
        false,
        headers,
        request,
    )
    .await
}

async fn serve(
    state: State<Arc<AppState>>,
    Path((book_id, book_format, version, sig)): Path<(i64, String, String, String)>,
    headers: HeaderMap,
    request: Request<Body>,
) -> Response {
    serve_inner(
        state.0,
        book_id,
        book_format,
        version,
        sig,
        false,
        headers,
        request,
    )
    .await
}

/// The stable, version-free URL a search engine should index: the current stored file for a visible book. The signed
/// `.../<version>/<sig>` URLs stay the download/cache URLs and declare this one as their canonical.
async fn serve_stable(
    state: State<Arc<AppState>>,
    Path((book_id, book_format)): Path<(i64, String)>,
    headers: HeaderMap,
    request: Request<Body>,
) -> Response {
    serve_inner(
        state.0,
        book_id,
        book_format,
        String::new(),
        String::new(),
        true,
        headers,
        request,
    )
    .await
}

/// A response for failures that are Rust's own (an unreadable database), with Flask's no-store headers.
fn server_error(message: &str) -> Response {
    tracing::error!("{message}");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        [
            (header::CACHE_CONTROL, "no-store, no-cache, must-revalidate"),
            (
                HeaderName::from_static("cloudflare-cdn-cache-control"),
                "no-store",
            ),
            (header::PRAGMA, "no-cache"),
        ],
        "Internal Server Error",
    )
        .into_response()
}

/// Every export lock wait ran out: the stored file would be different bytes under a URL the CDN keeps for a year, so
/// the client is told to retry instead.
fn export_busy() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [
            (header::RETRY_AFTER, "5"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        "Service Unavailable\n",
    )
        .into_response()
}

/// `416` for an unsatisfiable Range, naming the file size.
fn range_not_satisfiable(size: u64) -> Response {
    let mut response =
        (StatusCode::RANGE_NOT_SATISFIABLE, "Range Not Satisfiable\n").into_response();
    let out = response.headers_mut();
    out.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if let Ok(value) = HeaderValue::from_str(&format!("bytes */{size}")) {
        out.insert(header::CONTENT_RANGE, value);
    }
    response
}

#[allow(clippy::too_many_arguments)]
async fn serve_inner(
    state: Arc<AppState>,
    book_id: i64,
    book_format: String,
    version: String,
    sig: String,
    stable: bool,
    headers: HeaderMap,
    request: Request<Body>,
) -> Response {
    // `book_format.split(".")[0]`
    let book_format = book_format.split('.').next().unwrap_or("").to_owned();
    let settings = match state.settings().await {
        Ok(settings) => settings,
        Err(error) => return server_error(&format!("settings unavailable: {error}")),
    };
    let crawler = headers
        .get(header::USER_AGENT)
        .and_then(|value| value.to_str().ok())
        .is_some_and(is_crawler);
    if !stable
        && !signing::signature_matches(
            &state.secret(&settings),
            book_id,
            &book_format,
            &version,
            &sig,
        )
    {
        return (
            StatusCode::FOUND,
            [(
                header::LOCATION,
                format!("/download/{book_id}/{book_format}"),
            )],
            "",
        )
            .into_response();
    }

    // Anonymous browsing off turns the whole site into a login wall; the capability URL must not be the way around it.
    if !settings.anonymous_browse {
        return plain::not_found();
    }

    // A signed URL is a capability, but it must not keep serving a book that guest filters now hide.
    let guest_db = settings.metadata_db();
    let (guest_language, guest_denied, guest_allowed) = (
        settings.guest_language.clone(),
        settings.guest_denied_tags.clone(),
        settings.guest_allowed_tags.clone(),
    );
    let visible = tokio::task::spawn_blocking(move || {
        library::book_visible(
            &guest_db,
            book_id,
            &guest_language,
            &guest_denied,
            &guest_allowed,
        )
    })
    .await;
    if !matches!(visible, Ok(Ok(true))) {
        return plain::not_found();
    }
    let metadata_db = settings.metadata_db();
    let lookup_format = book_format.clone();
    let found = tokio::task::spawn_blocking(move || {
        library::find_format(&metadata_db, book_id, &lookup_format)
    })
    .await;
    let record = match found {
        Ok(Ok(Some(record))) => record,
        Ok(Ok(None)) => return plain::not_found(),
        Ok(Err(error)) => return server_error(&format!("metadata.db query failed: {error}")),
        Err(error) => return server_error(&format!("lookup task failed: {error}")),
    };

    if !stable {
        let current = match signing::version(record.last_modified.as_deref(), record.size) {
            Ok(current) => current,
            Err(_) => {
                return server_error(&format!("book {book_id} has an unreadable last_modified"));
            }
        };
        if version != current {
            // the book changed after this link was issued: go through /download for a fresh one
            return (
                StatusCode::FOUND,
                [
                    (
                        header::LOCATION,
                        format!("/download/{book_id}/{book_format}"),
                    ),
                    (header::CACHE_CONTROL, "private, no-store".into()),
                ],
            )
                .into_response();
        }
    }

    if settings.use_google_drive {
        return plain::not_supported("Google Drive libraries are not supported\n");
    }
    let disk = settings
        .book_path()
        .join(&record.book_path)
        .join(format!("{}.{book_format}", record.name));
    if !disk.is_file() {
        tracing::error!("File not found: {}", disk.display());
        return plain::not_found();
    }

    // Embedded metadata: one immutable export per (book, version, format), cached so only the first request pays
    // for Calibre.
    let mut staged = None;
    let mut path: PathBuf = disk.clone();
    // Set when the stored bytes stand in for a failed export: they must not be cached under the signed URL.
    let mut export_failed = false;
    if !stable && book_format != "kepub" && settings.embed_metadata && !crawler {
        let cache_root = state.cache_directory.join("exports");
        if let Some(cached) = export_cache::lookup(&cache_root, book_id, &book_format, &version) {
            path = cached;
        } else if let Some(dir) = settings.binaries_dir.as_deref() {
            let calibredb = std::path::Path::new(dir).join("calibredb");
            let permit = state
                .exports
                .acquire()
                .await
                .expect("the export semaphore is never closed");
            // Another request may have filled the cache while this one waited for the single export slot.
            if let Some(cached) = export_cache::lookup(&cache_root, book_id, &book_format, &version)
            {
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
                        match export_cache::store(
                            &cache_root,
                            book_id,
                            &book_format,
                            &version,
                            &file.path,
                        )
                        .await
                        {
                            Some(cached) => {
                                path = cached;
                                file.remove();
                            }
                            // Cache disabled or a write failure: serve the staged copy once.
                            None => {
                                path = file.path.clone();
                                staged = Some(file);
                            }
                        }
                    }
                    // Another calibre process holds the library for every retry: never serve the stored file under a
                    // signed URL.
                    export::Outcome::Busy => {
                        drop(permit);
                        return export_busy();
                    }
                    // The stored file is served when the export fails for any other reason.
                    export::Outcome::Failed => export_failed = true,
                }
            }
            drop(permit);
        }
    } else if book_format == "kepub" && settings.embed_metadata && settings.kepubify_configured {
        return plain::not_supported("kepub with embedded metadata is not supported\n");
    }

    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("localhost");
    let disposition = filename::content_disposition(
        record.title.as_deref(),
        record.first_author.as_deref(),
        &book_format,
        settings.unicode_filename,
    )
    // Flask raises ValueError (HTTP 500) for a book with no usable title and author; serve it under its file name.
    .or_else(|| {
        filename::content_disposition(
            Some(&record.name),
            None,
            &book_format,
            settings.unicode_filename,
        )
    });

    let size = tokio::fs::metadata(&path).await.map_or(0, |m| m.len());
    let mut response = match ServeFile::new(&path).oneshot(request).await {
        Ok(response) => response.map(Body::new),
        Err(error) => match error {},
    };
    // The open file handle outlives the unlink, so the staged copy can go as soon as the response exists.
    if let Some(staged) = staged {
        staged.remove();
    }
    if response.status() == StatusCode::RANGE_NOT_SATISFIABLE {
        return range_not_satisfiable(size);
    }
    if response.status().is_client_error() || response.status().is_server_error() {
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        return response;
    }

    let status = response.status();
    let success = status.is_success();
    // Flask sets these on whatever `send_from_directory` returned, so a 304 carries them too (without Last-Modified).
    let not_modified = status == StatusCode::NOT_MODIFIED;
    let out = response.headers_mut();
    // Flask's session machinery adds `Vary: Cookie` to every response; Caddy then replaces it with its own `Vary`.
    out.insert(header::VARY, HeaderValue::from_static("Cookie"));
    if success || not_modified {
        if success {
            out.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static(mime::for_format(&book_format)),
            );
        } else {
            out.remove(header::LAST_MODIFIED);
            out.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
        }
        if let Some(value) = disposition.and_then(|d| HeaderValue::from_str(&d).ok()) {
            out.insert(header::CONTENT_DISPOSITION, value);
        }
        out.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static(if stable {
                "public, max-age=3600"
            } else if crawler || export_failed {
                "private, no-store"
            } else {
                "public, max-age=31536000, immutable"
            }),
        );
        if export_failed {
            out.insert(
                HeaderName::from_static("cloudflare-cdn-cache-control"),
                HeaderValue::from_static("no-store"),
            );
        }
        // One stable canonical for both URL shapes; a signed URL consolidates into it instead of into a version that
        // changes with every metadata edit.
        let canonical =
            format!("<https://{host}/files/{book_id}/{book_format}>; rel=\"canonical\"");
        if let Ok(value) = HeaderValue::from_str(&canonical) {
            out.insert(HeaderName::from_static("link"), value);
        }
    }
    response
}

#[cfg(test)]
mod tests {
    use super::is_crawler;

    #[test]
    fn crawler_user_agents_are_recognised() {
        assert!(is_crawler(
            "Mozilla/5.0 (compatible; Googlebot/2.1; +http://www.google.com/bot.html)"
        ));
        assert!(is_crawler("Mozilla/5.0 (compatible; bingbot/2.0)"));
        assert!(is_crawler("GPTBot/1.0"));
        assert!(!is_crawler(
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) Chrome/152.0.0.0 Safari/537.36"
        ));
        assert!(!is_crawler("Hermes-Upload/1.0"));
    }
}
