//! Explicit retirement boundary for Flask's full book editor.
//!
//! The field-level manager at `/admin/books` is the supported editor.  The old full-form and conversion
//! endpoints must not mutate metadata or silently hand a submission to a different implementation, so GET
//! points editors at the manager and POST answers with a clear 410 Gone.

use crate::books_admin::{Editor, editor};
use crate::{AppState, auth_page, twofa};
use axum::Router;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use std::sync::Arc;

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/admin/book/convert/{id}", post(convert))
        .route("/admin/book/{id}", get(show).post(update))
}

async fn require_editor(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    path: &str,
) -> Result<Editor, Box<Response>> {
    editor(state, headers, path).await
}

async fn show(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<i64>,
) -> Response {
    let path = format!("/admin/book/{id}");
    if let Err(response) = require_editor(&state, &headers, &path).await {
        return *response;
    }
    twofa::redirect(&format!("/admin/books?q={id}"), None)
}

async fn update(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<i64>,
) -> Response {
    retired(&state, &headers, &format!("/admin/book/{id}")).await
}

async fn convert(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<i64>,
) -> Response {
    retired(&state, &headers, &format!("/admin/book/convert/{id}")).await
}

async fn retired(state: &Arc<AppState>, headers: &HeaderMap, path: &str) -> Response {
    let editor = match require_editor(state, headers, path).await {
        Ok(editor) => editor,
        Err(response) => return *response,
    };
    let (title, message, link) = if editor.locale.starts_with("en") {
        (
            "Book editor retired",
            "The legacy full editor has been retired. This submission was not saved; use the book manager instead.",
            "Open Manage Books",
        )
    } else {
        (
            "Editor buku lama dihentikan",
            "Editor buku lama telah dihentikan. Kiriman ini tidak disimpan; gunakan pengelola buku sebagai gantinya.",
            "Buka Kelola Buku",
        )
    };
    let body = auth_page::notice_page(
        &editor.settings.title,
        editor.locale,
        title,
        message,
        Some(("/admin/books", link)),
    );
    twofa::page(body, StatusCode::GONE)
}
