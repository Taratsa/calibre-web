//! Maintenance actions of the admin dashboard.
//!
//! The long-running producers are Rust jobs now: `/ocr/scan` (`ocr_job`), `/analysis/run` (`analysis_job`),
//! `/sentiment/run` and `/sentiment/book/<id>` (`tone_job`), `/entities/run` and `/entities/book/<id>` (`entity_job`)
//! and `/metadata_backup` (`metadata_backup_job`). Each handler checks the admin role and the CSRF token itself.
//! `/reconnect` stays an explicit `501`: Rust opens its databases per request and has no connection state to refresh.

use crate::AppState;
use crate::admin::require_admin;
use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde_json::json;
use std::sync::Arc;

const FORBIDDEN: (&str, &str) = (
    "Only administrators can use this maintenance action.",
    "Hanya administrator yang dapat menggunakan tindakan pemeliharaan ini.",
);

const RECONNECT_MESSAGE: &str =
    "Database reconnect is not available in the Rust-only maintenance surface";

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/ocr/scan", post(crate::ocr_job::scan_handler))
        .route(
            "/internal/ocr/recover",
            post(crate::ocr_extract::recovery::queue),
        )
        .route("/analysis/run", post(crate::analysis_job::run_handler))
        .route("/entities/run", post(crate::entity_job::run_handler))
        // The admin prefix is what Caddy's existing `@flask path /admin*` matcher forwards to this backend.
        .route("/admin/entities/run", post(crate::entity_job::run_handler))
        .route(
            "/entities/book/{book_id}",
            post(crate::entity_job::book_handler),
        )
        .route(
            "/admin/entities/book/{book_id}",
            post(crate::entity_job::book_handler),
        )
        .route("/sentiment/run", post(crate::tone_job::run_handler))
        .route(
            "/sentiment/book/{book_id}",
            post(crate::tone_job::book_handler),
        )
        .route(
            "/metadata_backup",
            post(crate::metadata_backup_job::run_handler),
        )
        .route("/admin/gallery/scan", post(crate::gallery::scan_handler))
        .route(
            "/internal/gallery/scan",
            post(crate::gallery::internal_scan_handler),
        )
        .route("/reconnect", get(reconnect))
}

fn response(status: StatusCode, message: &'static str) -> Response {
    let mut response = (
        status,
        json!({"success": false, "message": message}).to_string(),
    )
        .into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    response
}

async fn reconnect(State(state): State<Arc<AppState>>, headers: HeaderMap, uri: Uri) -> Response {
    if let Err(response) = require_admin(&state, &headers, uri.path(), FORBIDDEN).await {
        return *response;
    }
    response(StatusCode::NOT_IMPLEMENTED, RECONNECT_MESSAGE)
}
