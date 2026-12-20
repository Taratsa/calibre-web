//! `POST /admin/queue-workers`: how many background tasks may run at once (the dashboard's "Tasks running at once").
//!
//! The value lives in app.db (`job_queue_settings`) and takes effect at once; see `jobs.rs` for which tasks may
//! overlap. The result travels in the redirect (`/admin/view?workers=saved|error|csrf`).

use crate::admin::{Admin, require_admin};
use crate::twofa::{client_ip, csrf_ok, now, parse_form, redirect};
use crate::{AppState, authdb};
use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::post;
use std::sync::Arc;

const FORBIDDEN: (&str, &str) = (
    "Only administrators can change the task limit.",
    "Hanya administrator yang dapat mengubah batas tugas.",
);

pub fn routes() -> Router<Arc<AppState>> {
    Router::new().route("/admin/queue-workers", post(save))
}

fn redirect_303(location: &str) -> Response {
    let mut response = redirect(location, None);
    *response.status_mut() = StatusCode::SEE_OTHER;
    response
}

async fn save(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Bytes) -> Response {
    let admin: Admin = match require_admin(&state, &headers, "/admin/view", FORBIDDEN).await {
        Ok(admin) => admin,
        Err(response) => return *response,
    };
    let form = parse_form(&String::from_utf8_lossy(&body));
    let secret = state.secret(&admin.settings);
    if !csrf_ok(&state, &headers, &form, &secret, now()).await {
        return redirect_303("/admin/view?workers=csrf");
    }
    let requested = form
        .iter()
        .find(|(key, _)| key == "workers")
        .and_then(|(_, value)| value.trim().parse::<usize>().ok())
        .filter(|count| (1..=crate::jobs::MAX_WORKERS).contains(count));
    let Some(requested) = requested else {
        return redirect_303("/admin/view?workers=error");
    };
    let queue = state.queue().clone();
    let saved = tokio::task::spawn_blocking(move || queue.set_workers(requested))
        .await
        .unwrap_or_else(|error| Err(error.to_string()));
    match saved {
        Ok(count) => {
            let (app_db, user, ip) = (state.app_db.clone(), admin.id, client_ip(&headers));
            let _ = tokio::task::spawn_blocking(move || {
                authdb::audit_resource(
                    &app_db,
                    user,
                    "config",
                    "queue",
                    None,
                    &format!("Tasks running at once set to {count}"),
                    &ip,
                );
            })
            .await;
            redirect_303("/admin/view?workers=saved")
        }
        Err(error) => {
            tracing::error!("cannot save the task limit: {error}");
            redirect_303("/admin/view?workers=error")
        }
    }
}
