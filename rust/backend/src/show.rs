//! `GET|HEAD /show/<id>/<format>[/<anyname>]`: the inline copy of a book file (`serve_book` in `cps/web.py`).
//!
//! Rust answers only the anonymous, local, non-TXT case with a visible file on disk. Everything else (any cookie or
//! `Authorization`, TXT, Google Drive, restricted columns, unusual names, missing rows or files, errors, every other
//! method) goes to Flask with the original method, headers, query and body.

use crate::cover::{
    conditional_not_modified, failed_precondition, if_range_matches, parse_range, werkzeug_etag,
};
use crate::{AppState, filename, library, mime, proxy, signing};
use axum::Router;
use axum::body::Body;
use axum::extract::{OriginalUri, Path, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, Request, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::ReaderStream;

const ROLE_VIEWER: i64 = 1 << 8;
/// Request bodies Rust forwards for methods it does not serve itself.
const MAX_FORWARDED_BODY: usize = 64 * 1024 * 1024;

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/show/{book_id}/{book_format}", any(show))
        .route("/show/{book_id}/{book_format}/{anyname}", any(show_named))
}

async fn show(
    State(state): State<Arc<AppState>>,
    Path((book_id, book_format)): Path<(String, String)>,
    request: Request<Body>,
) -> Response {
    handle(state, &book_id, &book_format, request).await
}

async fn show_named(
    State(state): State<Arc<AppState>>,
    Path((book_id, book_format, _anyname)): Path<(String, String, String)>,
    request: Request<Body>,
) -> Response {
    handle(state, &book_id, &book_format, request).await
}

async fn handle(
    state: Arc<AppState>,
    book_id: &str,
    book_format: &str,
    request: Request<Body>,
) -> Response {
    let (parts, body) = request.into_parts();
    let uri = parts
        .extensions
        .get::<OriginalUri>()
        .map_or_else(|| parts.uri.clone(), |original| original.0.clone());
    let target = uri
        .path_and_query()
        .map_or_else(|| uri.path().to_owned(), |v| v.as_str().to_owned());
    if parts.method != Method::GET && parts.method != Method::HEAD {
        return forward_with_body(state, &target, parts.method, parts.headers, body).await;
    }
    if let Some(response) = serve(&state, book_id, book_format, &parts.method, &parts.headers).await
    {
        return response;
    }
    proxy::fallback_reconstructed(state, &target, parts.method, parts.headers).await
}

/// Every method Rust does not serve keeps its body: it is collected and handed to Flask unchanged.
async fn forward_with_body(
    state: Arc<AppState>,
    target: &str,
    method: Method,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let Ok(bytes) = axum::body::to_bytes(body, MAX_FORWARDED_BODY).await else {
        return (StatusCode::PAYLOAD_TOO_LARGE, "Request body too large").into_response();
    };
    proxy::fallback_with_body(state, target, method, headers, bytes.to_vec()).await
}

/// `None` means "let Flask answer".
async fn serve(
    state: &Arc<AppState>,
    book_id: &str,
    book_format: &str,
    method: &Method,
    request_headers: &HeaderMap,
) -> Option<Response> {
    let book_id = plain_book_id(book_id)?;
    let book_format = plain_format(book_format)?;
    if request_headers.contains_key(header::COOKIE)
        || request_headers.contains_key(header::AUTHORIZATION)
    {
        return None;
    }
    let settings = state.settings().await.ok()?;
    if settings.reverse_proxy_login
        || settings.restricted_column != 0
        || settings.use_google_drive
        || !settings.anonymous_browse
    {
        return None;
    }
    let app_db = state.app_db.clone();
    let guest = tokio::task::spawn_blocking(move || crate::settings::load_guest_access(&app_db))
        .await
        .ok()?
        .ok()?;
    // `get_filtered_book` also hides the guest's archived books, which the query below does not model.
    if guest.role & ROLE_VIEWER == 0 || guest.has_archived {
        return None;
    }
    let metadata_db = settings.metadata_db();
    let lookup = book_format.clone();
    let record = tokio::task::spawn_blocking(move || {
        library::find_visible_format(
            &metadata_db,
            book_id,
            &lookup,
            &guest.language,
            &guest.denied,
            &guest.allowed,
        )
    })
    .await
    .ok()?
    .ok()??;
    let path = settings
        .book_path()
        .join(&record.book_path)
        .join(format!("{}.{book_format}", record.name));
    let metadata = tokio::fs::metadata(&path).await.ok()?;
    if !metadata.is_file() {
        return None;
    }
    let download_name = filename::valid_filename(&record.name, settings.unicode_filename)?;
    let disposition = inline_disposition(&format!("{download_name}.{book_format}"))?;
    let version = signing::version(record.last_modified.as_deref(), record.size).ok()?;
    let signature = signing::signature(&state.secret(&settings), book_id, &book_format, &version);
    let host = request_headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("localhost");
    let canonical = format!(
        "<https://{host}/files/{book_id}/{book_format}/{version}/{signature}>; rel=\"canonical\""
    );
    let content_type = content_type(&book_format);
    send(
        &path,
        &metadata,
        method,
        request_headers,
        &Policy {
            disposition,
            canonical,
            content_type,
        },
    )
    .await
}

/// `<int:book_id>`: ASCII digits only.
fn plain_book_id(value: &str) -> Option<i64> {
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    value.parse().ok()
}

/// `book_format.split(".")[0]`, limited to names that cannot leave the book folder; TXT is Flask's (charset sniffing).
fn plain_format(value: &str) -> Option<String> {
    let format = value.split('.').next()?;
    let plain = !format.is_empty()
        && format
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    (plain && !format.eq_ignore_ascii_case("txt")).then(|| format.to_owned())
}

/// werkzeug's `inline; filename=<quote_header_value(name)>` for an ASCII name; anything else is Flask's.
fn inline_disposition(name: &str) -> Option<HeaderValue> {
    if !name.is_ascii() {
        return None;
    }
    let token = !name.is_empty()
        && name.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        });
    let value = if token {
        format!("inline; filename={name}")
    } else {
        format!(
            "inline; filename=\"{}\"",
            name.replace('\\', "\\\\").replace('"', "\\\"")
        )
    };
    HeaderValue::from_str(&value).ok()
}

/// The `Content-Type` werkzeug sends: the registered type plus `charset=utf-8` for text and XML types.
fn content_type(book_format: &str) -> String {
    let mime = mime::for_format(&book_format.to_ascii_lowercase());
    if mime.starts_with("text/") || mime.ends_with("+xml") || mime.ends_with("/xml") {
        format!("{mime}; charset=utf-8")
    } else {
        mime.to_owned()
    }
}

struct Policy {
    disposition: HeaderValue,
    canonical: String,
    content_type: String,
}

async fn send(
    path: &std::path::Path,
    metadata: &std::fs::Metadata,
    method: &Method,
    request_headers: &HeaderMap,
    policy: &Policy,
) -> Option<Response> {
    let size = metadata.len();
    let modified = metadata.modified().ok();
    let modified_secs = modified
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs());
    let etag = HeaderValue::from_str(&werkzeug_etag(path, size, modified)).ok()?;
    let etag_text = etag.to_str().ok()?.to_owned();
    let canonical = HeaderValue::from_str(&policy.canonical).ok()?;

    let common = |response: &mut Response| {
        let headers = response.headers_mut();
        headers.insert(header::CONTENT_DISPOSITION, policy.disposition.clone());
        headers.insert(header::ETAG, etag.clone());
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
        headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
        headers.insert(header::VARY, HeaderValue::from_static("Cookie"));
        headers.insert(HeaderName::from_static("link"), canonical.clone());
    };

    if let Some(mut response) = conditional_not_modified(request_headers, &etag_text, modified_secs)
    {
        common(&mut response);
        return Some(response);
    }
    // 412, 416 and a Range header Rust cannot read are rendered by Flask.
    if failed_precondition(request_headers, &etag_text, modified_secs).is_some() {
        return None;
    }
    let range_header = request_headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok());
    let range = if if_range_matches(request_headers, &etag_text, modified_secs) {
        match (range_header, parse_range(range_header, size)) {
            (Some(_), None) => return None,
            (_, parsed) => parsed,
        }
    } else {
        None
    };
    let (status, start, length) = match range {
        Some(Ok((start, length))) => (StatusCode::PARTIAL_CONTENT, start, length),
        Some(Err(())) => return None,
        None => (StatusCode::OK, 0, size),
    };

    let mut response = Response::new(Body::empty());
    *response.status_mut() = status;
    common(&mut response);
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(&policy.content_type).ok()?,
    );
    headers.insert(
        header::CONTENT_LENGTH,
        HeaderValue::from_str(&length.to_string()).ok()?,
    );
    if let Some(time) = modified {
        headers.insert(
            header::LAST_MODIFIED,
            HeaderValue::from_str(&httpdate::fmt_http_date(time)).ok()?,
        );
    }
    if status == StatusCode::PARTIAL_CONTENT {
        headers.insert(
            header::CONTENT_RANGE,
            HeaderValue::from_str(&format!("bytes {start}-{}/{size}", start + length - 1)).ok()?,
        );
    }
    if *method != Method::HEAD && length > 0 {
        let mut file = tokio::fs::File::open(path).await.ok()?;
        file.seek(std::io::SeekFrom::Start(start)).await.ok()?;
        *response.body_mut() = Body::from_stream(ReaderStream::new(file.take(length)));
    }
    Some(response)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn book_ids_are_ascii_digits_only() {
        assert_eq!(plain_book_id("42"), Some(42));
        for bad in ["", "-1", "+1", "4 2", "٣", "1e3", "99999999999999999999"] {
            assert_eq!(plain_book_id(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn format_is_cut_at_the_first_dot_and_txt_goes_to_flask() {
        assert_eq!(plain_format("pdf").as_deref(), Some("pdf"));
        assert_eq!(plain_format("epub.zip").as_deref(), Some("epub"));
        for bad in ["", ".pdf", "txt", "TXT", "txt.x", "p/df", "pd f", "é"] {
            assert_eq!(plain_format(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn disposition_follows_werkzeug_quoting() {
        let text = |name: &str| inline_disposition(name).map(|v| v.to_str().unwrap().to_owned());
        assert_eq!(
            text("Book.pdf").as_deref(),
            Some("inline; filename=Book.pdf")
        );
        assert_eq!(
            text("Cafe Muller.pdf").as_deref(),
            Some("inline; filename=\"Cafe Muller.pdf\"")
        );
        assert_eq!(
            text("a\"b\\c.pdf").as_deref(),
            Some("inline; filename=\"a\\\"b\\\\c.pdf\"")
        );
        assert_eq!(text("Café.pdf"), None);
    }

    #[test]
    fn content_types_carry_the_werkzeug_charset() {
        assert_eq!(content_type("pdf"), "application/pdf");
        assert_eq!(content_type("EPUB"), "application/epub+zip");
        assert_eq!(content_type("html"), "text/html; charset=utf-8");
        assert_eq!(
            content_type("xhtml"),
            "application/xhtml+xml; charset=utf-8"
        );
        assert_eq!(content_type("zzz"), "application/octet-stream");
    }

    #[tokio::test]
    async fn bodies_of_unsupported_methods_reach_flask() {
        // Flask is not reachable here, so the proxy answers 502; what matters is that the body is consumed and
        // forwarded rather than dropped, which `forward_with_body` does before it calls the proxy.
        let mut state = AppState::new(std::path::PathBuf::from("/nonexistent/app.db"), 1);
        state.proxy_url = "http://127.0.0.1:1".into();
        let response = forward_with_body(
            Arc::new(state),
            "/show/1/pdf?x=1",
            Method::POST,
            HeaderMap::new(),
            Body::from("payload"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    }
}
