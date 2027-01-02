//! Superadmin review of agent metadata proposals.
//!
//! The review page itself is Astro (`frontend/src/pages/admin/agent-changes.astro`, like `/admin/view`); this module
//! serves the session-authenticated pieces next to it:
//! - `GET /api/admin/agent-changes?page=N[&per_page=M]` (default 50 per page, max 200): one page of pending proposals
//!   with their book's current field values, the true pending total, and recent decisions, read by Astro server-side
//!   with the browser's session cookie (mirrors `/api/admin/dashboard`).
//! - `POST /admin/agent-changes/<id>/approve|reject`: the form actions, gated on a real signed-in `ROLE_ADMIN` account
//!   and Flask-WTF CSRF, redirecting back to `/admin/agent-changes?done=…` or `?error=…`.
//! - `POST /admin/agent-changes/apply`: bulk approval of ticked `ids` (`scope=selected`) or every pending proposal
//!   (`scope=all`); redirects with `?done=applied&count=N[&skipped=M]` or the single-decision error codes.
//! - `/api/admin/agent-access` (session JSON), `POST /admin/agent-access/create` and
//!   `POST /admin/agent-access/<id>/revoke`: the API key dashboard (`frontend/src/pages/admin/agent-access.astro`).
//!   The new token is shown once through the HttpOnly `pustaka_agent_key` cookie set on the create redirect; the
//!   Astro page reads and immediately clears it. Tokens are never stored or written to the audit log.
//!
//! The bearer-token agent API in `admin_api.rs`/`agent_changes.rs` can only create proposals; only these
//! session-authenticated actions apply them or hand out keys.

use crate::admin::{ROLE_ADMIN, require_admin};
use crate::twofa::{client_ip, csrf_ok, field, now, parse_form, redirect};
use crate::{AppState, agent_changes, agent_keys, authdb, session, settings};
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;

const PAGE: &str = "/admin/agent-changes";
/// Pending proposals shown per page of the review page unless `per_page` asks otherwise (capped at 200).
const PENDING_PER_PAGE: usize = 50;
const PENDING_MAX_PER_PAGE: usize = 200;
const FORBIDDEN: (&str, &str) = (
    "Only administrators can review agent changes.",
    "Hanya administrator yang dapat meninjau perubahan agen.",
);
const ACCESS_PAGE: &str = "/admin/agent-access";
const ACCESS_FORBIDDEN: (&str, &str) = (
    "Only administrators can manage agent API keys.",
    "Hanya administrator yang dapat mengelola kunci API agen.",
);
/// Short-lived cookie carrying a freshly created token from the POST redirect to the GET page (shown once).
pub const FLASH_COOKIE: &str = "pustaka_agent_key";

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/admin/agent-changes", get(list))
        .route("/admin/agent-changes/{id}/file", get(download_file))
        .route("/admin/agent-changes/media/{name}", get(clipping_image))
        .route("/admin/agent-changes/{id}/approve", post(approve))
        .route("/admin/agent-changes/{id}/reject", post(reject))
        .route("/admin/agent-changes/apply", post(apply_many))
        .route("/api/admin/agent-access", get(access_list))
        .route("/admin/agent-access/create", post(access_create))
        .route("/admin/agent-access/{id}/revoke", post(access_revoke))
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

async fn list(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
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
    let per_page = query
        .get("per_page")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(PENDING_PER_PAGE)
        .clamp(1, PENDING_MAX_PER_PAGE);
    let requested_page = query
        .get("page")
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|page| *page > 0)
        .unwrap_or(1);
    let app_db = state.app_db.clone();
    let metadata_path = settings.metadata_db();
    let result = tokio::task::spawn_blocking(move || -> Result<Value, rusqlite::Error> {
        let names = settings::open_read_only(&app_db)
            .map(|conn| user_names(&conn))
            .unwrap_or_default();
        // The total comes from the database: `list_page` only returns the current page.
        let total = agent_changes::pending_count(&app_db)?;
        let pages = (total.max(0) as usize).div_ceil(per_page);
        let page = if pages == 0 {
            1
        } else {
            requested_page.min(pages)
        };
        let pending = agent_changes::list_page(
            &app_db,
            Some("pending"),
            None,
            per_page,
            (page - 1) * per_page,
        )?;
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
        // Upper bound for a bulk "all pages" file replacement: nothing newer than what this page saw.
        let latest = agent_changes::pending_ids(&app_db)?
            .last()
            .copied()
            .unwrap_or(0);
        Ok(json!({
            "latest_pending": latest,
            "pending": pending,
            "recent": recent,
            "pending_count": total,
            "page": page,
            "per_page": per_page,
            "pages": pages,
        }))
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

/// Session JSON for the `/admin/agent-access` page: every key (never the token or its hash), the active limit, and
/// whether the static `ADMIN_API_TOKEN` is configured. Admin only: 401 anonymous, 403 for other roles.
async fn access_list(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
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
            json!({"error": "Only administrators can manage agent API keys"}),
        );
    }
    let app_db = state.app_db.clone();
    let env_token = crate::admin_api::env_token().is_some();
    let result = tokio::task::spawn_blocking(move || -> Result<Value, rusqlite::Error> {
        let names = settings::open_read_only(&app_db)
            .map(|conn| user_names(&conn))
            .unwrap_or_default();
        let keys: Vec<Value> = agent_keys::list(&app_db)?
            .into_iter()
            .map(|key| {
                json!({
                    "id": key.id,
                    "name": key.name,
                    "created_by": key.created_by,
                    "created_by_name": key.created_by.and_then(|id| names.get(&id).cloned()),
                    "created_at": key.created_at,
                    "last_used_at": key.last_used_at,
                    "revoked_at": key.revoked_at,
                    "active": key.revoked_at.is_none(),
                })
            })
            .collect();
        Ok(json!({
            "keys": keys,
            "max_active": agent_keys::MAX_ACTIVE_KEYS,
            "env_token": env_token,
        }))
    })
    .await;
    match result {
        Ok(Ok(value)) => json_response(StatusCode::OK, value),
        Ok(Err(failure)) => {
            tracing::warn!(%failure, "agent access listing failed");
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

/// `POST /admin/agent-access/create`: creates a named key (admin + CSRF). The plaintext token travels only in the
/// HttpOnly flash cookie to `/admin/agent-access`, where the page shows it once and clears the cookie.
async fn access_create(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let admin = match require_admin(&state, &headers, ACCESS_PAGE, ACCESS_FORBIDDEN).await {
        Ok(admin) => admin,
        Err(response) => return *response,
    };
    let form = parse_form(&String::from_utf8_lossy(&body));
    if !csrf_ok(&state, &headers, &form, &admin.secret, now()).await {
        return redirect_303(&format!("{ACCESS_PAGE}?error=csrf"));
    }
    let name = field(&form, "name").unwrap_or("").to_owned();
    let app_db = state.app_db.clone();
    let ip = client_ip(&headers);
    let admin_id = admin.id;
    let outcome = tokio::task::spawn_blocking(
        move || -> Result<(agent_keys::ApiKey, String), agent_keys::CreateError> {
            let (key, token) = agent_keys::create(&app_db, &name, admin_id)?;
            authdb::audit_resource(
                &app_db,
                admin_id,
                "agent_api_key",
                "agent_api_key",
                Some(&key.id.to_string()),
                &format!("Created API key '{}'", key.name),
                &ip,
            );
            Ok((key, token))
        },
    )
    .await;
    match outcome {
        Ok(Ok((key, token))) => {
            let cookie = format!(
                "{FLASH_COOKIE}={token}; Path={ACCESS_PAGE}; Max-Age=120; HttpOnly; Secure; SameSite=Strict"
            );
            redirect(&format!("{ACCESS_PAGE}?created={}", key.id), Some(cookie))
        }
        Ok(Err(agent_keys::CreateError::InvalidName(_))) => {
            redirect_303(&format!("{ACCESS_PAGE}?error=name"))
        }
        Ok(Err(agent_keys::CreateError::Limit)) => {
            redirect_303(&format!("{ACCESS_PAGE}?error=limit"))
        }
        Ok(Err(agent_keys::CreateError::Db(failure))) => {
            tracing::warn!(%failure, "creating an agent API key failed");
            redirect_303(&format!("{ACCESS_PAGE}?error=db"))
        }
        Err(_) => redirect_303(&format!("{ACCESS_PAGE}?error=db")),
    }
}

/// `POST /admin/agent-access/<id>/revoke`: revokes a key (admin + CSRF); its row stays for the record.
async fn access_revoke(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    body: Bytes,
) -> Response {
    let admin = match require_admin(&state, &headers, ACCESS_PAGE, ACCESS_FORBIDDEN).await {
        Ok(admin) => admin,
        Err(response) => return *response,
    };
    let form = parse_form(&String::from_utf8_lossy(&body));
    if !csrf_ok(&state, &headers, &form, &admin.secret, now()).await {
        return redirect_303(&format!("{ACCESS_PAGE}?error=csrf"));
    }
    let app_db = state.app_db.clone();
    let ip = client_ip(&headers);
    let admin_id = admin.id;
    let outcome =
        tokio::task::spawn_blocking(move || -> Result<Option<String>, rusqlite::Error> {
            let name = agent_keys::revoke(&app_db, id)?;
            if let Some(name) = &name {
                authdb::audit_resource(
                    &app_db,
                    admin_id,
                    "agent_api_key",
                    "agent_api_key",
                    Some(&id.to_string()),
                    &format!("Revoked API key '{name}'"),
                    &ip,
                );
            }
            Ok(name)
        })
        .await;
    match outcome {
        Ok(Ok(Some(_))) => redirect_303(&format!("{ACCESS_PAGE}?done=revoked&id={id}")),
        Ok(Ok(None)) => redirect_303(&format!("{ACCESS_PAGE}?error=notfound")),
        Ok(Err(failure)) => {
            tracing::warn!(%failure, "revoking agent API key {id} failed");
            redirect_303(&format!("{ACCESS_PAGE}?error=db"))
        }
        Err(_) => redirect_303(&format!("{ACCESS_PAGE}?error=db")),
    }
}

async fn download_file(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<i64>,
) -> Response {
    if let Err(response) = require_admin(&state, &headers, PAGE, FORBIDDEN).await {
        return *response;
    }
    let db = state.app_db.clone();
    let proposal = tokio::task::spawn_blocking(move || agent_changes::get(&db, id)).await;
    let Ok(Ok(Some(row))) = proposal else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if row.status != "pending" || row.changes.get("replacement").is_none() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Ok(file) = tokio::fs::File::open(crate::agent_files::pending(&state.app_db, id)).await
    else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let ext = if row.changes["replacement"]["format"] == "PDF" {
        "pdf"
    } else {
        "epub"
    };
    (
        [
            ("content-type", "application/octet-stream".to_owned()),
            (
                "content-disposition",
                format!("attachment; filename=proposal-{id}.{ext}"),
            ),
            ("cache-control", "private, no-store".to_owned()),
            ("cloudflare-cdn-cache-control", "no-store".to_owned()),
        ],
        axum::body::Body::from_stream(tokio_util::io::ReaderStream::new(file)),
    )
        .into_response()
}

/// An image of a clipping proposal, for the review page; it is not public until the proposal is approved.
async fn clipping_image(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Response {
    if let Err(response) = require_admin(&state, &headers, PAGE, FORBIDDEN).await {
        return *response;
    }
    let path = crate::clipping_media::find(&state.app_db, &name, true);
    crate::clipping_media::response(path, "private, no-store").await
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

#[derive(Default)]
struct BulkOutcome {
    applied: usize,
    failed: usize,
    skipped: usize,
}

/// `&page=N` from the hidden `page` field of the review forms (only past page 1), so a decision or bulk apply returns
/// to the page the admin was looking at.
fn page_suffix(form: &[(String, String)]) -> String {
    match field(form, "page").and_then(|value| value.parse::<usize>().ok()) {
        Some(page) if page > 1 => format!("&page={page}"),
        _ => String::new(),
    }
}

/// `POST /admin/agent-changes/apply`: approves several pending proposals in one request (admin + CSRF). `scope=all`
/// applies every pending proposal; otherwise only the ticked `ids`. File replacements need `replace=yes`, and with
/// `scope=all` only those up to id `until` (the newest one the admin's page knew about). Each proposal goes through the same
/// `agent_changes::approve` claim/apply path as a single decision, so a proposal already decided elsewhere is skipped,
/// not re-applied. A failure on one book does not stop the rest; the redirect reports applied and skipped counts.
async fn apply_many(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let admin = match require_admin(&state, &headers, PAGE, FORBIDDEN).await {
        Ok(admin) => admin,
        Err(response) => return *response,
    };
    let form = parse_form(&String::from_utf8_lossy(&body));
    let page = page_suffix(&form);
    if !csrf_ok(&state, &headers, &form, &admin.secret, now()).await {
        return redirect_303(&format!("{PAGE}?error=csrf{page}"));
    }
    let apply_all = field(&form, "scope") == Some("all");
    let ids: Vec<i64> = if apply_all {
        let app_db = state.app_db.clone();
        match tokio::task::spawn_blocking(move || agent_changes::pending_ids(&app_db)).await {
            Ok(Ok(ids)) => ids,
            Ok(Err(failure)) => {
                tracing::warn!(%failure, "listing pending agent changes failed");
                return redirect_303(&format!("{PAGE}?error=db{page}"));
            }
            Err(_) => return redirect_303(&format!("{PAGE}?error=db{page}")),
        }
    } else {
        let mut ids: Vec<i64> = form
            .iter()
            .filter(|(key, _)| key == "ids")
            .filter_map(|(_, value)| value.parse::<i64>().ok())
            .collect();
        ids.sort_unstable();
        ids.dedup();
        ids
    };
    if ids.is_empty() {
        if apply_all {
            return redirect_303(PAGE);
        }
        return redirect_303(&format!("{PAGE}?error=select{page}"));
    }
    let (app_db, settings) = (state.app_db.clone(), admin.settings.clone());
    let (admin_id, ip) = (admin.id, client_ip(&headers));
    let confirmed = field(&form, "replace") == Some("yes");
    let until = field(&form, "until").and_then(|value| value.parse::<i64>().ok());
    // Ticked file replacements without the confirmation: apply nothing, so the admin can tick it and resubmit.
    if !apply_all && !confirmed {
        let (app_db, ids) = (app_db.clone(), ids.clone());
        let unconfirmed = tokio::task::spawn_blocking(move || -> rusqlite::Result<bool> {
            for id in ids {
                if agent_changes::get(&app_db, id)?.is_some_and(|row| {
                    row.status == "pending" && row.changes.get("replacement").is_some()
                }) {
                    return Ok(true);
                }
            }
            Ok(false)
        })
        .await;
        match unconfirmed {
            Ok(Ok(false)) => {}
            Ok(Ok(true)) => return redirect_303(&format!("{PAGE}?error=replace{page}")),
            _ => return redirect_303(&format!("{PAGE}?error=db{page}")),
        }
    }
    let outcome = tokio::task::spawn_blocking(move || {
        let mut outcome = BulkOutcome::default();
        for id in ids {
            let replace = confirmed && (!apply_all || until.is_some_and(|until| id <= until));
            match agent_changes::approve(&app_db, &settings, id, admin_id, &ip, replace) {
                Ok(agent_changes::ApproveOutcome::Applied { .. }) => outcome.applied += 1,
                Ok(agent_changes::ApproveOutcome::Failed(_)) => outcome.failed += 1,
                Ok(
                    agent_changes::ApproveOutcome::Conflict
                    | agent_changes::ApproveOutcome::NotFound,
                ) => outcome.skipped += 1,
                Err(failure) => {
                    tracing::warn!(%failure, id, "bulk agent change approval failed");
                    outcome.failed += 1;
                }
            }
        }
        outcome
    })
    .await;
    let Ok(outcome) = outcome else {
        return redirect_303(&format!("{PAGE}?error=db{page}"));
    };
    let skipped = outcome.failed + outcome.skipped;
    if outcome.applied > 0 {
        let mut location = format!("{PAGE}?done=applied&count={}", outcome.applied);
        if skipped > 0 {
            location.push_str(&format!("&skipped={skipped}"));
        }
        location.push_str(&page);
        redirect_303(&location)
    } else if outcome.failed > 0 {
        redirect_303(&format!("{PAGE}?error=failed{page}"))
    } else {
        redirect_303(&format!("{PAGE}?error=conflict{page}"))
    }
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
    let page = page_suffix(&form);
    if !csrf_ok(&state, &headers, &form, &admin.secret, now()).await {
        return redirect_303(&format!("{PAGE}?error=csrf{page}"));
    }
    let (app_db, settings) = (state.app_db.clone(), admin.settings.clone());
    let (admin_id, ip) = (admin.id, client_ip(&headers));
    let confirmed = field(&form, "replace") == Some("yes");
    let outcome = tokio::task::spawn_blocking(move || -> Result<Outcome, rusqlite::Error> {
        if approve {
            if !confirmed
                && agent_changes::get(&app_db, id)?.is_some_and(|row| {
                    row.status == "pending" && row.changes.get("replacement").is_some()
                })
            {
                return Ok(Outcome::ConfirmFile);
            }
            Ok(
                match agent_changes::approve(&app_db, &settings, id, admin_id, &ip, confirmed)? {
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
        Ok(Ok(Outcome::ConfirmFile)) => format!("{PAGE}?error=replace&id={id}{page}"),
        Ok(Ok(Outcome::Applied)) => format!("{PAGE}?done=approved&id={id}{page}"),
        Ok(Ok(Outcome::Rejected)) => format!("{PAGE}?done=rejected&id={id}{page}"),
        Ok(Ok(Outcome::Failed)) => format!("{PAGE}?error=failed&id={id}{page}"),
        Ok(Ok(Outcome::NotFound)) => format!("{PAGE}?error=notfound{page}"),
        Ok(Ok(Outcome::Conflict)) => format!("{PAGE}?error=conflict{page}"),
        Ok(Err(failure)) => {
            tracing::warn!(?failure, "agent change decision failed");
            format!("{PAGE}?error=db{page}")
        }
        Err(_) => format!("{PAGE}?error=db{page}"),
    };
    redirect_303(&location)
}

enum Outcome {
    ConfirmFile,
    Applied,
    Rejected,
    Failed,
    NotFound,
    Conflict,
}
