//! The guest-accessible PDF viewer shell (`GET /read/<id>/pdf`) and the EPUB reader dispatch.
//! These shells render only the public reader pages; every case that cannot be answered here gets a plain response.

use crate::{AppState, library, locale, plain, signing};
use axum::Router;
use axum::extract::{OriginalUri, Path, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use std::sync::Arc;

const ROLE_DOWNLOAD: i64 = 1 << 1;
const ROLE_VIEWER: i64 = 1 << 8;

const TEMPLATE: &str = include_str!("templates/readpdf.html");
const GOOGLE_BLOCK: &str = "    {% if g.google_site_verification|length > 0 %}\n      <meta name=\"google-site-verification\" content=\"{{g.google_site_verification}}\">\n    {% endif %}\n";
// no trailing newline: the template's own newline after the include stays
const UMAMI_BLOCK: &str = "    {% set umami_event = 'pdf-read' %}{% set umami_book_id = pdffile %}{% set umami_format = 'pdf' %}\n    {% include 'umami_reader.html' %}";
const DOWNLOAD_OPEN: &str = "{% if current_user.role_download() %}\n";
const DOWNLOAD_CLOSE: &str = "{% endif %}\n";

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/read/{book_id}/{format}", get(pdf_reader))
        .route("/read/{book_id}/{format}/", get(pdf_reader))
        .route("/api/read/{book_id}/pdf", get(pdf_viewer_json))
}

/// What the Astro viewer needs for one PDF, after the same gates as the HTML shell: the signed file URL, the title, and
/// whether the download control is shown. `None` is the not-found answer (unknown, hidden, archived or no viewer role).
#[derive(serde::Serialize)]
pub struct PdfViewer {
    pub book_id: i64,
    pub title: String,
    pub pdf_url: String,
    pub download: bool,
}

/// The viewer's gates, shared by `/read/<id>/pdf` and `/api/read/<id>/pdf`, in the same order as before: library settings,
/// login, the viewer role, archived books, then visibility. `Err` is the not-found or refusal response to send.
pub async fn pdf_viewer_data(
    state: &Arc<AppState>,
    book_id: i64,
    path: &str,
    headers: &HeaderMap,
) -> Result<PdfViewer, Box<Response>> {
    let settings = match state.settings().await {
        Ok(settings) => settings,
        Err(error) => {
            tracing::error!("PDF reader settings unavailable: {error}");
            return Err(Box::new(plain::internal_error()));
        }
    };
    if settings.reverse_proxy_login || settings.restricted_column != 0 || settings.use_google_drive {
        return Err(Box::new(plain::not_supported(
            "This library setting is not supported\n",
        )));
    }
    // Reuse Flask's login_required gate. Identity itself is resolved below so an invalid cookie remains anonymous.
    if let Err(response) = crate::legacy::gate(state, headers, path).await {
        return Err(response);
    }
    let Some((access, _signed_in)) = crate::download::identity(state, &settings, headers).await
    else {
        return Err(Box::new(plain::internal_error()));
    };
    if access.role & ROLE_VIEWER == 0 {
        return Err(Box::new(plain::not_found()));
    }
    let app_db = state.app_db.clone();
    let identity_id = access.id;
    let archived = tokio::task::spawn_blocking(move || {
        let conn = crate::settings::open_read_only(&app_db)?;
        conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM archived_book WHERE user_id = ?1 AND book_id = ?2 AND is_archived)",
            [identity_id, book_id],
            |row| row.get::<_, i64>(0),
        )
    })
    .await;
    match archived {
        Ok(Ok(value)) if value != 0 => return Err(Box::new(plain::not_found())),
        Ok(Ok(_)) => {}
        Ok(Err(error)) => {
            tracing::error!("PDF reader archive query failed: {error}");
            return Err(Box::new(plain::internal_error()));
        }
        Err(error) => {
            tracing::error!("PDF reader archive task failed: {error}");
            return Err(Box::new(plain::internal_error()));
        }
    }
    let metadata_db = settings.metadata_db();
    let language = access.language.clone();
    let denied = access.denied.clone();
    let allowed = access.allowed.clone();
    let found = tokio::task::spawn_blocking(move || {
        library::find_visible_pdf_reader_book(&metadata_db, book_id, &language, &denied, &allowed)
    })
    .await;
    let book = match found {
        Ok(Ok(Some(book))) => book,
        Ok(Ok(None)) => return Err(Box::new(plain::not_found())),
        Ok(Err(error)) => {
            tracing::error!("PDF reader metadata query failed: {error}");
            return Err(Box::new(plain::internal_error()));
        }
        Err(error) => {
            tracing::error!("PDF reader metadata task failed: {error}");
            return Err(Box::new(plain::internal_error()));
        }
    };
    let pdf_url = match (
        book.pdf_size,
        signing::version(book.last_modified.as_deref(), book.pdf_size),
    ) {
        (Some(_), Ok(version)) => {
            let signature = signing::signature(&state.secret(&settings), book_id, "pdf", &version);
            format!("/files/{book_id}/pdf/{version}/{signature}")
        }
        // No PDF format: Flask points the viewer at `/show`, whose own 404 the reader then shows.
        _ => format!("/show/{book_id}/pdf"),
    };
    Ok(PdfViewer {
        book_id,
        title: book.title,
        pdf_url,
        download: access.role & ROLE_DOWNLOAD != 0,
    })
}

/// `GET /api/read/<id>/pdf`: the viewer's data as JSON, private and never cached, so the public Astro page can fetch it
/// with the visitor's own cookie. Gated exactly like `/read/<id>/pdf`, which uses the same `pdf_viewer_data`.
async fn pdf_viewer_json(
    State(state): State<Arc<AppState>>,
    Path(book_id): Path<String>,
    uri: OriginalUri,
    headers: HeaderMap,
) -> Response {
    let plain_digits = !book_id.is_empty() && book_id.bytes().all(|byte| byte.is_ascii_digit());
    let Ok(id) = book_id.parse::<i64>() else {
        return plain::not_found();
    };
    if !plain_digits {
        return plain::not_found();
    }
    let path = uri.0.path().to_owned();
    match pdf_viewer_data(&state, id, &path, &headers).await {
        Ok(viewer) => {
            let mut response = axum::Json(viewer).into_response();
            response
                .headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
            response
                .headers_mut()
                .insert(header::VARY, HeaderValue::from_static("Cookie"));
            response
        }
        Err(response) => *response,
    }
}

async fn pdf_reader(
    State(state): State<Arc<AppState>>,
    Path((book_id, format)): Path<(String, String)>,
    uri: OriginalUri,
    headers: HeaderMap,
) -> Response {
    let path = uri.0.path_and_query().map_or_else(
        || uri.0.path().to_owned(),
        |value| value.as_str().to_owned(),
    );
    // Flask's `<int:book_id>` converter accepts only ASCII digits. A trailing slash is not part of this route.
    let plain_digits = !book_id.is_empty() && book_id.bytes().all(|byte| byte.is_ascii_digit());
    let parsed = match book_id.parse::<i64>() {
        Ok(id) if plain_digits && !uri.0.path().ends_with('/') => id,
        _ => return plain::not_found(),
    };
    // The EPUB shell is owned by `epub_page`; a missing response is its explicit not-found boundary.
    if format == "epub" {
        return crate::epub_page::render(&state, parsed, &format, &headers)
            .await
            .unwrap_or_else(plain::not_found);
    }
    if format != "pdf" {
        return plain::not_found();
    }
    let book_id = parsed;
    let viewer = match pdf_viewer_data(&state, book_id, &path, &headers).await {
        Ok(viewer) => viewer,
        Err(response) => return *response,
    };
    let pdf_url = viewer.pdf_url;
    let title = viewer.title;
    let label = locale::pdf_reader_label(
        headers
            .get(header::ACCEPT_LANGUAGE)
            .and_then(|value| value.to_str().ok()),
    )
    .or_else(|| locale::pdf_reader_label(Some("en")))
    .unwrap_or("PDF Reader");
    // Jinja (no trim_blocks) keeps the whitespace around a block tag: the tag becomes empty but its indentation and
    // newline stay. A false `if` leaves the text before the tag and the newline after `endif`.
    let verification = std::env::var("GOOGLE_SITE_VERIFICATION").unwrap_or_default();
    let verification = if verification.is_empty() {
        "    \n".to_owned()
    } else {
        format!(
            "    \n      <meta name=\"google-site-verification\" content=\"{}\">\n    \n",
            escape_html(&verification)
        )
    };
    let mut page = TEMPLATE
        .replace(GOOGLE_BLOCK, &verification)
        .replace("{{_('PDF Reader')}}", &escape_html(label))
        .replace("{{title}}", &escape_html(&title))
        .replace("{{ pdf_url }}", &pdf_url)
        .replace("{{ book_id }}", &book_id.to_string())
        .replace(UMAMI_BLOCK, &umami_script(book_id, &title));
    page = replace_static_urls(page);
    page = if viewer.download {
        // the open and close tag lines are empty lines
        page.replace(DOWNLOAD_OPEN, "\n")
            .replace(DOWNLOAD_CLOSE, "\n")
    } else {
        remove_blocks(&page, DOWNLOAD_OPEN, DOWNLOAD_CLOSE, "\n")
    };
    if page.contains("{{") || page.contains("{%") {
        tracing::error!("unresolved Jinja markup in the PDF reader template");
        return plain::internal_error();
    }

    let mut response = (StatusCode::OK, page).into_response();
    response.headers_mut().insert(
        HeaderName::from_static(crate::security::READER_PAGE),
        HeaderValue::from_static("1"),
    );
    let out = response.headers_mut();
    out.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    out.insert(header::VARY, HeaderValue::from_static("Cookie"));
    out.insert(
        HeaderName::from_static("x-robots-tag"),
        HeaderValue::from_static("noindex"),
    );
    response
}

/// `url_for('static', filename=...)` for the fixed set of assets the template names.
pub(crate) fn replace_static_urls(page: String) -> String {
    let mut page = page;
    for name in [
        "favicon.ico",
        "css/libs/viewer.css",
        "locale/locale.json",
        "js/libs/pdf.mjs",
        "cmaps/",
        "standard_fonts/",
        "css/images/",
        "wasm/",
        "iccs/",
        "js/libs/pdf.worker.mjs",
        "js/libs/viewer.mjs",
    ] {
        page = page.replace(
            &format!("{{{{ url_for('static', filename='{name}') }}}}"),
            &format!("/static/{name}"),
        );
    }
    page
}

/// Replaces every `opening ... closing` span (the Jinja `{% if %}` blocks whose condition is false) with
/// `replacement`: the blank line Jinja leaves where the tag lines were.
pub(crate) fn remove_blocks(
    input: &str,
    opening: &str,
    closing: &str,
    replacement: &str,
) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find(opening) {
        out.push_str(&rest[..start]);
        let after = &rest[start + opening.len()..];
        match after.find(closing) {
            Some(end) => {
                out.push_str(replacement);
                rest = &after[end + closing.len()..];
            }
            None => return out,
        }
    }
    out.push_str(rest);
    out
}

/// `markupsafe.escape`.
pub(crate) fn escape_html(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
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

/// `umami_reader.html` with its three `tojson` values. Jinja's `tojson` escapes `<`, `>`, `&` and `'` as `\u003c`,
/// `\u003e`, `\u0026`, `\u0027`, so the script cannot be closed from a book title.
fn umami_script(book_id: i64, title: &str) -> String {
    let title = crate::pyjson::tojson(title);
    format!(
        "    \n    \n<script defer=\"\" src=\"https://umami.kenadera.org/script.js\" data-website-id=\"0b57aeb6-d996-4d88-89fc-59ada511cd9c\" data-performance=\"true\" data-do-not-track=\"true\" type=\"text/javascript\" data-cfasync=\"false\"></script>\n<script type=\"text/javascript\" data-cfasync=\"false\">\n  window.addEventListener('load', function () {{\n    if (window.umami && typeof window.umami.track === 'function') {{\n      window.umami.track(\"pdf-read\", {{\n        book_id: {book_id},\n        format: \"pdf\",\n        title: {title}\n      }});\n    }}\n  }});\n</script>"
    )
}

#[cfg(test)]
mod tests {
    use super::remove_blocks;

    #[test]
    fn removes_only_the_marked_blocks() {
        assert_eq!(remove_blocks("a[x]b[y]c", "[", "]", ""), "abc");
        assert_eq!(remove_blocks("a[unclosed", "[", "]", ""), "a");
    }
}
