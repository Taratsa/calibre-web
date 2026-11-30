//! `POST /ajax/updateThumbnails`: queue the local-library cover thumbnail pass.
//!
//! The dashboard's existing button calls this path. It is deliberately a small adapter: the work is the queue job in
//! `thumbnail_job.rs`, the same CSRF/admin gate as the other Rust admin actions, and the response shape the plain admin
//! JavaScript already consumes (`{success, message, task_id}`).

use crate::AppState;
use crate::admin::require_admin;
use crate::thumbnail_job::GenerateCoverThumbnails;
use crate::twofa::{csrf_ok, now};
use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use serde_json::json;
use std::sync::Arc;

const FORBIDDEN: (&str, &str) = (
    "Only administrators can generate cover thumbnails.",
    "Hanya administrator yang dapat membuat thumbnail sampul.",
);

pub fn routes() -> Router<Arc<AppState>> {
    Router::new().route("/ajax/updateThumbnails", post(run))
}

fn json_response(status: StatusCode, value: serde_json::Value) -> Response {
    let mut response = (status, value.to_string()).into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    response
}

async fn cover_generation_enabled(app_db: &std::path::Path) -> bool {
    let app_db = app_db.to_owned();
    tokio::task::spawn_blocking(move || {
        crate::settings::open_read_only(&app_db)
            .ok()
            .and_then(|connection| {
                connection
                    .query_row(
                        "SELECT config_schedule_generate_book_covers FROM settings LIMIT 1",
                        [],
                        |row| row.get::<_, Option<i64>>(0),
                    )
                    .ok()
            })
            .unwrap_or(Some(0))
            .unwrap_or(0)
            != 0
    })
    .await
    .unwrap_or(false)
}

async fn run(State(state): axum::extract::State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let admin = match require_admin(&state, &headers, "/admin/view", FORBIDDEN).await {
        Ok(admin) => admin,
        Err(response) => return *response,
    };
    let token = headers
        .get("x-csrftoken")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    let form = vec![("csrf_token".to_owned(), token.to_owned())];
    if !csrf_ok(&state, &headers, &form, &admin.secret, now()).await {
        return json_response(
            StatusCode::BAD_REQUEST,
            json!({"success": false, "message": "CSRF token missing"}),
        );
    }
    if !cover_generation_enabled(&state.app_db).await {
        return json_response(
            StatusCode::OK,
            json!({"success": false, "message": "Cover thumbnail generation is disabled"}),
        );
    }
    if state
        .queue()
        .tasks()
        .iter()
        .any(|task| task.name == "Cover Thumbnails" && !task.stat.dead())
    {
        return json_response(
            StatusCode::CONFLICT,
            json!({"success": false, "message": "A cover thumbnail task is already running"}),
        );
    }
    let settings = match state.settings().await {
        Ok(settings) => settings,
        Err(error) => {
            return json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"success": false, "message": error}),
            );
        }
    };
    let job = GenerateCoverThumbnails::from_settings(
        state.app_db.clone(),
        &settings,
        state.cache_directory.clone(),
        -1,
    );
    let task_id = state.queue().add(Some(&admin.name), job, false);
    json_response(
        StatusCode::OK,
        json!({
            "success": true,
            "message": "Thumbnail refresh queued.",
            "task_id": task_id.to_string()
        }),
    )
}
