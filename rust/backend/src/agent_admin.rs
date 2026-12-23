//! Superadmin review of agent metadata proposals.
//!
//! The review page itself is Astro (`frontend/src/pages/admin/agent-changes.astro`, like `/admin/view`); this module
//! serves the session-authenticated pieces next to it:
//! - `GET /api/admin/agent-changes`: pending proposals with their book's current field values and recent decisions,
//!   read by Astro server-side with the browser's session cookie (mirrors `/api/admin/dashboard`).
//! - `POST /admin/agent-changes/<id>/approve|reject`: the form actions, gated on a real signed-in `ROLE_ADMIN` account
//!   and Flask-WTF CSRF, redirecting back to `/admin/agent-changes?done=…` or `?error=…`.
//!
//! The bearer-token agent API in `admin_api.rs`/`agent_changes.rs` can only create proposals; only these
//! session-authenticated actions apply them.

use crate::admin::{ROLE_ADMIN, require_admin};
use crate::twofa::{client_ip, csrf_ok, now, parse_form, redirect};
use crate::{AppState, agent_changes, session, settings};
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;

const PAGE: &str = "/admin/agent-changes";
const FORBIDDEN: (&str, &str) = (
    "Only administrators can review agent changes.",
    "Hanya administrator yang dapat meninjau perubahan agen.",
);

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/admin/agent-changes", get(list))
        .route("/admin/agent-changes/{id}/approve", post(approve))
        .route("/admin/agent-changes/{id}/reject", post(reject))
}

fn json_response(status: StatusCode, value: Value) -> Response {
    let mut response = (status, axum::Json(value)).into_response();
    let headers = response.headers_mut();
    headers.insert(
        axum::http::header::CACHE_CONTROL,
        "private, no-store".parse().unwrap(),
    );
    headers.insert("cloudflare-cdn-cache-control", "no-store".parse().unwrap());
    headers.insert(
        axum::http::header::VARY,
        "Cookie, Accept-Language".parse().unwrap(),
    );
    response
}

fn redirect_303(location: &str) -> Response {
    let mut response = redirect(location, None);
    *response.status_mut() = StatusCode::SEE_OTHER;
    response
}

fn user_names(conn: &Connection) -> HashMap<i64, String> {
    let mut names = HashMap::new();
    if let Ok(mut statement) = conn.prepare("SELECT id, name FROM user")
        && let Ok(rows) = statement.query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, Option<String>>(1)?))
        })
    {
        for (id, name) in rows.flatten() {
            names.insert(id, name.unwrap_or_default());
        }
    }
    names
}

/// The item shape the Astro page renders: the proposal, the book title, and the book's current value for every field
/// the proposal wants to change.
fn item(
    proposal: &agent_changes::Proposal,
    metadata: Option<&Connection>,
    names: &HashMap<i64, String>,
) -> Value {
    let book = metadata.and_then(|conn| {
        agent_changes::read_book(conn, proposal.book_id)
            .ok()
            .flatten()
    });
    let book_title = book
        .as_ref()
        .and_then(|value| value.get("title"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let current = book
        .as_ref()
        .map(|value| agent_changes::current_values(value, &proposal.changes))
        .unwrap_or(Value::Null);
    json!({
        "id": proposal.id,
        "book_id": proposal.book_id,
        "book_title": book_title,
        "changes": proposal.changes,
        "current": current,
        "note": proposal.note,
        "status": proposal.status,
        "created_at": proposal.created_at,
        "decided_by": proposal.decided_by,
        "decided_by_name": proposal.decided_by.and_then(|id| names.get(&id).cloned()),
        "decided_at": proposal.decided_at,
        "applied_at": proposal.applied_at,
        "error": proposal.error,
    })
}

async fn list(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let settings = match state.settings().await {
        Ok(settings) => (*settings).clone(),
        Err(_) => {
            return json_response(
                StatusCode::SERVICE_UNAVAILABLE,
                json!({"error": "Settings could not be read"}),
            );
        }
    };
    let Ok(session::Who::User(access)) = session::identify(&state, &settings, &headers).await
    else {
        return json_response(
            StatusCode::UNAUTHORIZED,
            json!({"error": "Authentication required"}),
        );
    };
    if access.role & ROLE_ADMIN == 0 {
        return json_response(
            StatusCode::FORBIDDEN,
            json!({"error": "Only administrators can review agent changes"}),
        );
    }
    let app_db = state.app_db.clone();
    let metadata_path = settings.metadata_db();
    let result = tokio::task::spawn_blocking(move || -> Result<Value, rusqlite::Error> {
        let names = settings::open_read_only(&app_db)
            .map(|conn| user_names(&conn))
            .unwrap_or_default();
        let pending = agent_changes::list(&app_db, Some("pending"), None, 200)?;
        let recent = agent_changes::recent_decided(&app_db, 20)?;
        let metadata = settings::open_read_only(&metadata_path).ok();
        let pending: Vec<Value> = pending
            .iter()
            .map(|proposal| item(proposal, metadata.as_ref(), &names))
            .collect();
        let recent: Vec<Value> = recent
            .iter()
            .map(|proposal| item(proposal, metadata.as_ref(), &names))
            .collect();
        Ok(json!({ "pending": pending, "recent": recent, "pending_count": pending.len() }))
    })
    .await;
    match result {
        Ok(Ok(value)) => json_response(StatusCode::OK, value),
        Ok(Err(failure)) => {
            tracing::warn!(%failure, "agent changes listing failed");
            json_response(
                StatusCode::SERVICE_UNAVAILABLE,
                json!({"error": "The database could not be read"}),
            )
        }
        Err(_) => json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"error": "Internal error"}),
        ),
    }
}

async fn approve(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    body: Bytes,
) -> Response {
    decide(state, headers, id, body, true).await
}

async fn reject(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    body: Bytes,
) -> Response {
    decide(state, headers, id, body, false).await
}

async fn decide(
    state: Arc<AppState>,
    headers: HeaderMap,
    id: i64,
    body: Bytes,
    approve: bool,
) -> Response {
    let admin = match require_admin(&state, &headers, PAGE, FORBIDDEN).await {
        Ok(admin) => admin,
        Err(response) => return *response,
    };
    let form = parse_form(&String::from_utf8_lossy(&body));
    if !csrf_ok(&state, &headers, &form, &admin.secret, now()).await {
        return redirect_303(&format!("{PAGE}?error=csrf"));
    }
    let (app_db, settings) = (state.app_db.clone(), admin.settings.clone());
    let (admin_id, ip) = (admin.id, client_ip(&headers));
    let outcome = tokio::task::spawn_blocking(move || -> Result<Outcome, rusqlite::Error> {
        if approve {
            Ok(
                match agent_changes::approve(&app_db, &settings, id, admin_id, &ip)? {
                    agent_changes::ApproveOutcome::Applied { .. } => Outcome::Applied,
                    agent_changes::ApproveOutcome::Failed(_) => Outcome::Failed,
                    agent_changes::ApproveOutcome::NotFound => Outcome::NotFound,
                    agent_changes::ApproveOutcome::Conflict => Outcome::Conflict,
                },
            )
        } else {
            Ok(match agent_changes::reject(&app_db, id, admin_id)? {
                agent_changes::Decision::Done => Outcome::Rejected,
                agent_changes::Decision::NotFound => Outcome::NotFound,
                agent_changes::Decision::Conflict => Outcome::Conflict,
            })
        }
    })
    .await;
    let location = match outcome {
        Ok(Ok(Outcome::Applied)) => format!("{PAGE}?done=approved&id={id}"),
        Ok(Ok(Outcome::Rejected)) => format!("{PAGE}?done=rejected&id={id}"),
        Ok(Ok(Outcome::Failed)) => format!("{PAGE}?error=failed&id={id}"),
        Ok(Ok(Outcome::NotFound)) => format!("{PAGE}?error=notfound"),
        Ok(Ok(Outcome::Conflict)) => format!("{PAGE}?error=conflict"),
        Ok(Err(failure)) => {
            tracing::warn!(?failure, "agent change decision failed");
            format!("{PAGE}?error=db")
        }
        Err(_) => format!("{PAGE}?error=db"),
    };
    redirect_303(&location)
}

enum Outcome {
    Applied,
    Rejected,
    Failed,
    NotFound,
    Conflict,
}
