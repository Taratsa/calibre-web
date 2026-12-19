//! The guest-accessible PDF viewer API (`GET /api/read/<id>/pdf`). Astro renders the public reader shells.

use crate::{AppState, library, plain, signing};
use axum::Router;
use axum::extract::{OriginalUri, Path, State};
use axum::http::{HeaderMap, HeaderValue, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use std::sync::Arc;

pub fn routes() -> Router<Arc<AppState>> {
    Router::new().route("/api/read/{book_id}/pdf", get(pdf_viewer_json))
}

/// What the Astro viewer needs for one PDF, after the same gates as the HTML shell: the signed file URL, the title, and
/// whether the download control is shown. `None` is the not-found answer (unknown, hidden, archived or no viewer role).
#[derive(serde::Serialize)]
pub struct PdfViewer {
    pub book_id: i64,
    pub title: String,
    pub pdf_url: String,
    pub download: bool,
    /// Catalogue details for the sidebar's Details pane. Raw Calibre values: the page decides what to show.
    pub authors: Vec<String>,
    pub publisher: Option<String>,
    pub pubdate: Option<String>,
    pub timestamp: Option<String>,
    pub series: Option<String>,
    pub series_index: Option<f64>,
    pub languages: Vec<String>,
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
    if settings.reverse_proxy_login || settings.restricted_column != 0 || settings.use_google_drive
    {
        return Err(Box::new(plain::not_supported(
            "This library setting is not supported\n",
        )));
    }
    // Reuse Flask's login_required gate. Identity itself is resolved below so an invalid cookie remains anonymous.
    crate::legacy::gate(state, headers, path).await?;
    let Some((access, _signed_in)) = crate::download::identity(state, &settings, headers).await
    else {
        return Err(Box::new(plain::internal_error()));
    };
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
        // Downloading is not role-gated: every visitor who can read the book gets the download control.
        download: true,
        authors: book.authors,
        publisher: book.publisher,
        pubdate: book.pubdate,
        timestamp: book.timestamp,
        series: book.series,
        series_index: book.series_index,
        languages: book.languages,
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
            response.headers_mut().insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("private, no-store"),
            );
            response
                .headers_mut()
                .insert(header::VARY, HeaderValue::from_static("Cookie"));
            response
        }
        Err(response) => *response,
    }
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
