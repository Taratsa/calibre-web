//! `POST /api/webhook/upload`: the upload bot's way of adding a book. Port of `cps/api.py: api_webhook_upload`, which
//! is `file_handling_on_upload` + `create_book_on_upload` + `update_dir_structure` for a single PDF or EPUB.
//!
//! The account must be signed in with `ROLE_UPLOAD` (the bot's `hermes` is). The metadata comes from `meta::epub` /
//! `meta::pdf` with Flask's `uploader.process()` fallbacks (a blank title is the file name, a blank or "unknown" author is
//! the editor's "Unknown"). The book is created in ONE transaction; the folder, the file and the cover are written inside
//! it and removed again when the commit fails, so a failed upload never leaves a half-made book.
//!
//! Differences from Flask, on purpose (documented in AGENTS.md): the comment is stored as uploaded (Flask sanitises it
//! with nh3 at write time; the book page sanitises on render), and the duplicate index is only marked pending (the
//! debounced scan belongs to Flask's worker until the queue is ported).

use crate::book_create::create_book;
use crate::{AppState, authdb, session, settings};
use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Multipart, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use serde_json::{Value, json};
use std::sync::Arc;
const ROLE_UPLOAD: i64 = 1 << 2;

/// Flask compatibility limit for the webhook body, including multipart framing. Axum's default is only a few MiB.
const MAX_UPLOAD_BYTES: usize = 180 * 1024 * 1024;

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/webhook/upload", post(upload))
        .layer(DefaultBodyLimit::max(MAX_UPLOAD_BYTES))
}

pub(crate) fn json_response(status: StatusCode, body: Value) -> Response {
    let mut response = (status, body.to_string()).into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    headers.insert(
        header::HeaderName::from_static("cloudflare-cdn-cache-control"),
        HeaderValue::from_static("no-store"),
    );
    response
}

pub(crate) fn failure(status: StatusCode, message: impl Into<String>) -> Response {
    json_response(status, json!({ "error": message.into() }))
}

fn url_for(headers: &HeaderMap, book: i64) -> String {
    let host = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    let scheme = headers
        .get("x-forwarded-proto")
        .and_then(|value| value.to_str().ok())
        .map_or("http", |value| {
            if value.starts_with("https") {
                "https"
            } else {
                "http"
            }
        });
    format!("{scheme}://{host}/book/{book}/")
}

async fn upload(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    mut form: Multipart,
) -> Response {
    let Ok(settings) = state.settings().await else {
        return failure(StatusCode::INTERNAL_SERVER_ERROR, "Settings unavailable");
    };
    let access = match session::identify(&state, &settings, &headers).await {
        Ok(session::Who::User(access)) => access,
        _ => return failure(StatusCode::UNAUTHORIZED, "Authentication required"),
    };
    if access.role & ROLE_UPLOAD == 0 {
        return failure(StatusCode::FORBIDDEN, "Upload permission required");
    }
    let started = std::time::Instant::now();
    // The bot posts one file in `file`; Flask rejects anything but PDF and EPUB.
    let mut uploaded: Option<(String, Bytes)> = None;
    loop {
        match form.next_field().await {
            Ok(Some(field)) => {
                if field.name() != Some("file") {
                    continue;
                }
                let name = field.file_name().unwrap_or("").to_owned();
                match field.bytes().await {
                    Ok(bytes) => uploaded = Some((name, bytes)),
                    Err(error) => {
                        return failure(
                            StatusCode::BAD_REQUEST,
                            format!("cannot read the file: {error}"),
                        );
                    }
                }
                break;
            }
            Ok(None) => break,
            Err(error) => {
                return failure(
                    StatusCode::BAD_REQUEST,
                    format!("cannot read the form: {error}"),
                );
            }
        }
    }
    let Some((name, bytes)) = uploaded else {
        return failure(StatusCode::BAD_REQUEST, "No file provided");
    };
    let extension = name
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_lowercase())
        .unwrap_or_default();
    if !matches!(extension.as_str(), "pdf" | "epub") {
        return failure(
            StatusCode::BAD_REQUEST,
            "Only PDF and EPUB files are allowed",
        );
    }
    let stem = name
        .rsplit_once('.')
        .map(|(stem, _)| stem.to_owned())
        .unwrap_or_else(|| name.clone());
    let temporary = std::env::temp_dir().join(format!(
        "pustaka-upload-{}.{}",
        crate::random::hex(8),
        extension
    ));
    if let Err(error) = std::fs::write(&temporary, bytes) {
        return failure(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("cannot store the upload: {error}"),
        );
    }
    let (app_db, user_locale, settings_copy, assets_dir) = (
        state.app_db.clone(),
        access.id,
        (*settings).clone(),
        state.assets_directory.clone(),
    );
    let locale = settings::open_read_only(&app_db)
        .and_then(|conn| {
            conn.query_row(
                "SELECT locale FROM user WHERE id = ?1",
                [user_locale],
                |row| row.get::<_, Option<String>>(0),
            )
        })
        .ok()
        .flatten()
        .unwrap_or_else(|| "en".to_owned());
    let received = started.elapsed();
    let warmer = state.clone();
    let outcome = tokio::task::spawn_blocking(move || {
        let created = create_book(
            &settings_copy,
            &app_db,
            &locale,
            &temporary,
            &extension,
            &stem,
            &assets_dir,
        );
        let _ = std::fs::remove_file(&temporary);
        if let Ok(book) = &created
            && book.has_cover
        {
            crate::thumbnail_job::enqueue(&warmer, &settings_copy, book.book_id);
        }
        created
    })
    .await;
    match outcome {
        Ok(Ok(created)) => {
            let (app_db, user, ip) = (
                state.app_db.clone(),
                access.id,
                crate::twofa::client_ip(&headers),
            );
            let details = format!("API upload: {}", created.title);
            let _ = tokio::task::spawn_blocking(move || {
                authdb::audit_resource(
                    &app_db,
                    user,
                    "upload",
                    "book",
                    Some(&created.book_id.to_string()),
                    &details,
                    &ip,
                );
            })
            .await;
            tracing::info!(
                "upload: book {} ({}) created by user {} (received in {} ms, stored in {} ms)",
                created.book_id,
                created.title,
                access.id,
                received.as_millis(),
                (started.elapsed() - received).as_millis()
            );
            json_response(
                StatusCode::OK,
                json!({
                    "book_id": created.book_id,
                    "title": created.title,
                    "author": created.author,
                    "description": created.description,
                    "publisher": created.meta.publisher,
                    "series": created.meta.series,
                    "series_id": created.meta.series_id,
                    "languages": created.meta.languages.join(","),
                    "tags": created.meta.tags,
                    "pubdate": created.meta.pubdate,
                    "url": url_for(&headers, created.book_id),
                }),
            )
        }
        Ok(Err(error)) => {
            tracing::error!("upload failed: {error}");
            failure(StatusCode::INTERNAL_SERVER_ERROR, error)
        }
        Err(error) => {
            tracing::error!("upload task failed: {error}");
            failure(StatusCode::INTERNAL_SERVER_ERROR, "error")
        }
    }
}
