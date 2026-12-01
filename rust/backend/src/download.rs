//! `GET /download/<id>/<fmt>[/<anyname>]`: authorize, count, then 302 to the signed `/files` URL.
//! Port of `download_link` + `get_download_redirect` (`cps/web.py`, `cps/helper.py`).
//!
//! This is the one route where Rust writes: the counter row in `app.db` (`downloads`), with the same upsert and
//! the same foreign-key enforcement as `ub.update_download`. A verified session keeps its user's role and filters; a
//! cookie that does not verify, an expired session and an `Authorization` header are the anonymous visitor. Settings
//! this build does not support (reverse-proxy login, Google Drive, a restricted column) answer 501; an unknown or
//! hidden book, an unknown format and a missing file answer a plain 404. Kindle clients get the same redirect (the
//! signed URL serves the file with the ASCII `filename=` Kindle needs).

use crate::{AppState, filename, library, plain, signing};
use axum::Router;
use axum::body::Body;
use axum::extract::{OriginalUri, Path, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use chrono::{DateTime, Utc};
use std::sync::Arc;

const ROLE_DOWNLOAD: i64 = 1 << 1;
const ROLE_ANONYMOUS: i64 = 1 << 5;
const UMAMI_WEBSITE_ID: &str = "0b57aeb6-d996-4d88-89fc-59ada511cd9c";

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route(
            "/download/{book_id}/{book_format}",
            get(download).head(download),
        )
        .route(
            "/download/{book_id}/{book_format}/{anyname}",
            get(download_named).head(download_named),
        )
}

async fn download(
    state: State<Arc<AppState>>,
    Path((book_id, book_format)): Path<(String, String)>,
    uri: OriginalUri,
    headers: HeaderMap,
) -> Response {
    handle(state.0, book_id, book_format, uri.0, headers).await
}

async fn download_named(
    state: State<Arc<AppState>>,
    Path((book_id, book_format, _anyname)): Path<(String, String, String)>,
    uri: OriginalUri,
    headers: HeaderMap,
) -> Response {
    handle(state.0, book_id, book_format, uri.0, headers).await
}

async fn handle(
    state: Arc<AppState>,
    book_id: String,
    book_format: String,
    uri: axum::http::Uri,
    headers: HeaderMap,
) -> Response {
    let settings = match state.settings().await {
        Ok(settings) => settings,
        Err(error) => {
            tracing::error!("download settings unavailable: {error}");
            return plain::internal_error();
        }
    };
    // Flask's `<int:book_id>` matches digits only.
    let Some(book_id) = Some(book_id.as_str())
        .filter(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|v| v.parse::<i64>().ok())
    else {
        return plain::not_found();
    };
    if settings.reverse_proxy_login || settings.use_google_drive || settings.restricted_column != 0
    {
        return plain::not_supported("This library setting is not supported\n");
    }
    let Some((access, signed_in)) = identity(&state, &settings, &headers).await else {
        return plain::internal_error();
    };
    if !signed_in && !settings.anonymous_browse {
        return login_redirect(&uri);
    }
    if access.role & ROLE_DOWNLOAD == 0 {
        return forbidden();
    }

    // `book_format.split(".")[0]`
    let book_format = book_format.split('.').next().unwrap_or("").to_owned();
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
        Ok(Ok(None)) => {
            return plain::not_found();
        }
        Ok(Err(error)) => {
            tracing::error!("download metadata query failed: {error}");
            return plain::internal_error();
        }
        Err(error) => {
            tracing::error!("download metadata task failed: {error}");
            return plain::internal_error();
        }
    };
    let disk = settings
        .book_path()
        .join(&record.book_path)
        .join(format!("{}.{book_format}", record.name));
    let version = signing::version(record.last_modified.as_deref(), record.size);
    let anyname = filename::valid_filename(&record.name, settings.unicode_filename);
    let (Ok(version), Some(anyname), true) = (version, anyname, disk.is_file()) else {
        return plain::not_found();
    };

    // `ub.update_download(book.id, current_user.id if authenticated and not anonymous else 0)`
    let user_id = if signed_in && access.role & ROLE_ANONYMOUS == 0 {
        access.id
    } else {
        0
    };
    let user_name = if user_id == 0 {
        settings.guest_name.clone()
    } else {
        format!("user {user_id}")
    };

    let counter_db = state.app_db.clone();
    let counted =
        tokio::task::spawn_blocking(move || increment(&counter_db, book_id, user_id, Utc::now()))
            .await;
    match counted {
        Ok(Ok(())) => {}
        // Never fail the download because the counter could not be written (what `ub.update_download` does).
        Ok(Err(error)) => {
            tracing::warn!("Unable to increment download counter for book {book_id}: {error}")
        }
        Err(error) => tracing::warn!("download counter task failed: {error}"),
    }
    track(
        &state,
        &user_name,
        &record.name,
        &book_format,
        &uri,
        &headers,
    );

    let signature = signing::signature(&state.secret(&settings), book_id, &book_format, &version);
    let location = format!(
        "/files/{book_id}/{}/{}/{signature}/{}",
        url_quote(&book_format),
        url_quote(&version),
        url_quote(&format!("{anyname}.{book_format}")),
    );
    redirect(&location)
}

/// Who asks: a verified session keeps its user's role and filters; a cookie that does not verify, an expired session
/// and an `Authorization` header are the anonymous visitor. `None` when even the guest row cannot be read.
pub(crate) async fn identity(
    state: &Arc<AppState>,
    settings: &crate::settings::Settings,
    headers: &HeaderMap,
) -> Option<(crate::settings::Access, bool)> {
    match crate::session::identify(state, settings, headers).await {
        Ok(crate::session::Who::User(access)) => Some((access, true)),
        Ok(crate::session::Who::Anonymous(access)) => Some((access, false)),
        Err(_) => {
            let app_db = state.app_db.clone();
            let guest =
                tokio::task::spawn_blocking(move || crate::settings::load_guest_access(&app_db))
                    .await
                    .ok()?
                    .ok()?;
            Some((guest, false))
        }
    }
}

/// `abort(403)`: the user has no download role.
pub(crate) fn forbidden() -> Response {
    let mut response = (StatusCode::FORBIDDEN, "Forbidden\n").into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// `login_required` on a library with anonymous browsing off: the login page, then back here.
pub(crate) fn login_redirect(uri: &axum::http::Uri) -> Response {
    let target = uri
        .path_and_query()
        .map_or_else(|| uri.path(), |v| v.as_str());
    let mut location = String::from("/login?next=");
    location.push_str(&url_quote(target).replace('/', "%2F").replace('?', "%3F"));
    let mut response = redirect(&location);
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// werkzeug's `redirect(location)` body and headers, plus the ones Flask adds to this response.
fn redirect(location: &str) -> Response {
    let html = escape_html(location);
    let body = format!(
        "<!doctype html>\n<html lang=en>\n<title>Redirecting...</title>\n<h1>Redirecting...</h1>\n\
         <p>You should be redirected automatically to the target URL: <a href=\"{html}\">{html}</a>. \
         If not, click the link.\n"
    );
    let mut response = (StatusCode::FOUND, Body::from(body)).into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    if let Ok(value) = HeaderValue::from_str(location) {
        headers.insert(header::LOCATION, value);
    }
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    headers.insert(header::VARY, HeaderValue::from_static("Cookie"));
    response
}

/// `markupsafe.escape`.
pub fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\'' => out.push_str("&#39;"),
            '"' => out.push_str("&#34;"),
            other => out.push(other),
        }
    }
    out
}

/// werkzeug's URL converter: `quote(value, safe="!$&'()*+,/:;=@")`.
fn url_quote(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b'_' | b'.'
                    | b'-'
                    | b'~'
                    | b'!'
                    | b'$'
                    | b'&'
                    | b'\''
                    | b'('
                    | b')'
                    | b'*'
                    | b'+'
                    | b','
                    | b'/'
                    | b':'
                    | b';'
                    | b'='
                    | b'@'
            )
        {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// `datetime.isoformat()` of an aware UTC time: no fraction at all when the microseconds are 0.
fn isoformat(now: DateTime<Utc>) -> String {
    let base = now.format("%Y-%m-%dT%H:%M:%S");
    match now.timestamp_subsec_micros() {
        0 => format!("{base}+00:00"),
        micros => format!("{base}.{micros:06}+00:00"),
    }
}

/// `ub.update_download`: the same upsert, on a connection with foreign keys enforced (user 0 is the
/// `__anonymous__` sentinel row, so the insert needs it).
pub(crate) fn increment(
    app_db: &std::path::Path,
    book_id: i64,
    user_id: i64,
    now: DateTime<Utc>,
) -> rusqlite::Result<()> {
    let mut conn = rusqlite::Connection::open_with_flags(
        app_db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(std::time::Duration::from_secs(30))?;
    conn.execute_batch("PRAGMA foreign_keys=ON")?;
    let tx = conn.transaction()?;
    tx.execute(
        "INSERT INTO downloads (book_id, user_id, hit_count, last_hit)
         VALUES (?1, ?2, 1, ?3)
         ON CONFLICT(user_id, book_id)
         DO UPDATE SET hit_count = COALESCE(downloads.hit_count, 0) + 1,
                       last_hit = excluded.last_hit",
        rusqlite::params![book_id, user_id, isoformat(now)],
    )?;
    tx.commit()
}

/// `_track_download_analytics`: the log line, then (unless `DNT: 1`) the Umami `file-download` event.
/// The event goes out in the background; Flask waits for it for up to 5 s, which a download need not do.
pub(crate) fn track(
    state: &Arc<AppState>,
    user: &str,
    name: &str,
    book_format: &str,
    uri: &axum::http::Uri,
    headers: &HeaderMap,
) {
    let text = |name: HeaderName| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_owned()
    };
    let ua = text(header::USER_AGENT);
    let ip = Some(text(HeaderName::from_static("cf-connecting-ip")))
        .filter(|v| !v.is_empty())
        .or_else(|| {
            Some(
                text(HeaderName::from_static("x-forwarded-for"))
                    .split(',')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_owned(),
            )
            .filter(|v| !v.is_empty())
        })
        .unwrap_or_default();
    let country = text(HeaderName::from_static("cf-ipcountry"));
    let file = format!("{name}.{book_format}");
    tracing::info!("Downloading file: '{file}' by {user} - ip: {ip}, country: {country}, ua: {ua}");
    if headers.get("dnt").and_then(|v| v.to_str().ok()) == Some("1") {
        return;
    }
    let Some(url) = state.umami_url.clone() else {
        return;
    };
    let host = text(header::HOST);
    let payload = serde_json::json!({
        "payload": {
            "hostname": host.split(':').next().unwrap_or(""),
            "language": text(header::ACCEPT_LANGUAGE),
            "url": percent_decode(uri.path()),
            "referrer": text(header::REFERER),
            "website": UMAMI_WEBSITE_ID,
            "name": "file-download",
            "data": {
                "file": file,
                "format": book_format,
                "client": "unknown",
                "country": country,
                "ua": ua,
            },
        },
        "type": "event",
    });
    let client = state.http_client.clone();
    let agent = if ua.is_empty() {
        "Calibre-Web/1.0".to_owned()
    } else {
        ua
    };
    tokio::spawn(async move {
        let sent = client
            .post(url)
            .timeout(std::time::Duration::from_secs(5))
            .header(header::USER_AGENT, agent)
            .header(header::CONTENT_TYPE, "application/json")
            .body(payload.to_string())
            .send()
            .await;
        if let Err(error) = sent {
            tracing::error!("Umami tracking failed: {error}");
        }
    });
}

/// `request.path`: the percent-decoded path (invalid UTF-8 is replaced, as werkzeug does).
fn percent_decode(path: &str) -> String {
    let bytes = path.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| (b as char).to_digit(16);
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2]))
        {
            out.push((hi * 16 + lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Timelike};

    #[test]
    fn quote_keeps_werkzeug_safe_characters() {
        assert_eq!(url_quote("a b&c'd(é).pdf"), "a%20b&c'd(%C3%A9).pdf");
        assert_eq!(url_quote("100%"), "100%25");
    }

    #[test]
    fn html_escape_matches_markupsafe() {
        assert_eq!(escape_html("a&b<c>'\""), "a&amp;b&lt;c&gt;&#39;&#34;");
    }

    #[test]
    fn isoformat_drops_a_zero_fraction() {
        let whole = Utc.with_ymd_and_hms(2026, 11, 27, 1, 2, 3).unwrap();
        assert_eq!(isoformat(whole), "2026-11-27T01:02:03+00:00");
        assert_eq!(
            isoformat(whole.with_nanosecond(5_000).unwrap()),
            "2026-11-27T01:02:03.000005+00:00"
        );
    }

    #[test]
    fn percent_decode_handles_truncated_escapes() {
        assert_eq!(
            percent_decode("/download/1/pdf/a%20b"),
            "/download/1/pdf/a b"
        );
        assert_eq!(percent_decode("/x%2"), "/x%2");
        assert_eq!(percent_decode("/x%"), "/x%");
    }
}
