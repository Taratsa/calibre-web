//! Explicit responses for maintenance actions whose long-running producers remain Flask-owned.
//!
//! These paths stay in the Rust router so an admin click cannot fall through to Astro or silently queue work in a
//! different process. The Rust service deliberately does not pretend to run OCR, corpus analysis, sentence tone or
//! metadata backup work. Every POST is authenticated and CSRF-protected before returning `501 Not Implemented`; the
//! reconnect GET is admin-only because Rust opens its databases per request and has no connection state to refresh.

use crate::AppState;
use crate::admin::require_admin;
use crate::twofa::{csrf_ok, now, parse_form};
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde_json::json;
use std::sync::Arc;

const FORBIDDEN: (&str, &str) = (
    "Only administrators can use this maintenance action.",
    "Hanya administrator yang dapat menggunakan tindakan pemeliharaan ini.",
);

const OCR_MESSAGE: &str = "OCR scanning is not available in the Rust-only maintenance surface";
const ANALYSIS_MESSAGE: &str =
    "Text analysis is not available in the Rust-only maintenance surface";
const SENTIMENT_MESSAGE: &str =
    "Sentence tone is not available in the Rust-only maintenance surface";
const METADATA_MESSAGE: &str =
    "Metadata backup is not available in the Rust-only maintenance surface";
const RECONNECT_MESSAGE: &str =
    "Database reconnect is not available in the Rust-only maintenance surface";

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/ocr/scan", post(unavailable_post))
        .route("/analysis/run", post(unavailable_post))
        .route("/sentiment/run", post(unavailable_post))
        .route("/metadata_backup", post(unavailable_post))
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

fn message(path: &str) -> &'static str {
    match path {
        "/ocr/scan" => OCR_MESSAGE,
        "/analysis/run" => ANALYSIS_MESSAGE,
        "/sentiment/run" => SENTIMENT_MESSAGE,
        "/metadata_backup" => METADATA_MESSAGE,
        "/reconnect" => RECONNECT_MESSAGE,
        _ => "This maintenance action is not available in the Rust-only maintenance surface",
    }
}

fn csrf_form(headers: &HeaderMap, body: &Bytes) -> Vec<(String, String)> {
    let mut form = parse_form(&String::from_utf8_lossy(body));
    if let Some(token) = headers
        .get("x-csrftoken")
        .and_then(|value| value.to_str().ok())
        .filter(|token| !token.is_empty())
    {
        // Match the other Rust admin endpoints: an explicit header takes precedence over a form field.
        form.push(("csrf_token".to_owned(), token.to_owned()));
    }
    form
}

async fn unavailable_post(State(state): State<Arc<AppState>>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let headers = parts.headers;
    let uri = parts.uri;
    let body = axum::body::to_bytes(body, 16 * 1024 * 1024)
        .await
        .unwrap_or_default();
    let path = uri.path();
    let admin = match require_admin(&state, &headers, path, FORBIDDEN).await {
        Ok(admin) => admin,
        Err(response) => return *response,
    };
    if !csrf_ok(
        &state,
        &headers,
        &csrf_form(&headers, &body),
        &admin.secret,
        now(),
    )
    .await
    {
        return response(StatusCode::BAD_REQUEST, "CSRF token missing or invalid");
    }
    response(StatusCode::NOT_IMPLEMENTED, message(path))
}

async fn reconnect(State(state): State<Arc<AppState>>, headers: HeaderMap, uri: Uri) -> Response {
    if let Err(response) = require_admin(&state, &headers, uri.path(), FORBIDDEN).await {
        return *response;
    }
    response(StatusCode::NOT_IMPLEMENTED, RECONNECT_MESSAGE)
}

#[cfg(test)]
mod tests {
    use super::{
        ANALYSIS_MESSAGE, METADATA_MESSAGE, OCR_MESSAGE, RECONNECT_MESSAGE, SENTIMENT_MESSAGE,
        message,
    };

    #[test]
    fn each_path_has_a_specific_unavailable_message() {
        assert_eq!(message("/ocr/scan"), OCR_MESSAGE);
        assert_eq!(message("/analysis/run"), ANALYSIS_MESSAGE);
        assert_eq!(message("/sentiment/run"), SENTIMENT_MESSAGE);
        assert_eq!(message("/metadata_backup"), METADATA_MESSAGE);
        assert_eq!(message("/reconnect"), RECONNECT_MESSAGE);
    }
}
