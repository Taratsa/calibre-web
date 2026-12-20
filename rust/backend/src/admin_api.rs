//! `/api/admin/v1/*`: a READ-ONLY status API for operators and tooling, authenticated by one bearer token.
//!
//! It exists so a person or an agent can inspect the running system (queue, task messages, OCR and entity speed, audit
//! trail, fixity, gallery, the user list without secrets) without a browser session, which Cloudflare's challenge and
//! Turnstile make impossible for scripts. Properties that keep it safe to leave on:
//! - Off unless `ADMIN_API_TOKEN` holds at least 32 characters; then every route answers 404 (not 401), so the API's
//!   existence is not advertised.
//! - GET only (`/api/admin/v1/*` with another method answers 405) and every database is opened read-only. No handler
//!   queues, cancels, edits or deletes anything.
//! - The token is compared in constant time; wrong or missing credentials are limited to 10 a minute per client address,
//!   after which the answer is 429 even for the right token, so a guessing run cannot be confirmed.
//! - No secret is ever returned: no password hash, 2FA secret, recovery code, session, `.key`, SMTP password or OAuth
//!   field. User rows carry id, name, e-mail, role and counts only.
//! - Caddy does not route this prefix: it is reachable only on the Docker network (`calibre-web-automated:8084`) or
//!   through `docker exec`. Every response is `private, no-store`.

use crate::jobs::{Stat, TaskView};
use crate::{AppState, entity_stats, ocr_stats};
use axum::Json;
use axum::Router;
use axum::extract::{ConnectInfo, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use subtle::ConstantTimeEq;

const MIN_TOKEN_CHARS: usize = 32;
const FAILURES_PER_MINUTE: usize = 10;
/// The most rows a list endpoint returns, whatever `limit` asks for.
const MAX_ROWS: usize = 500;

/// GET runs the handler; any other method goes through the same gate, so it is 404 while the API is off and 405 once
/// the caller has the token (axum's own 405 would answer before the gate and reveal that the route exists).
fn read_only<H, T>(handler: H) -> axum::routing::MethodRouter<Arc<AppState>>
where
    H: axum::handler::Handler<T, Arc<AppState>>,
    T: 'static,
{
    get(handler).fallback(not_found)
}

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/admin/v1", read_only(index))
        .route("/api/admin/v1/", read_only(index))
        .route("/api/admin/v1/health", read_only(health))
        .route("/api/admin/v1/tasks", read_only(tasks))
        .route("/api/admin/v1/queue", read_only(queue))
        .route("/api/admin/v1/users", read_only(users))
        .route("/api/admin/v1/audit", read_only(audit))
        .route("/api/admin/v1/ocr", read_only(ocr))
        .route("/api/admin/v1/entities", read_only(entities))
        .route("/api/admin/v1/gallery", read_only(gallery))
        .route("/api/admin/v1/fixity", read_only(fixity))
        .route("/api/admin/v1/library", read_only(library))
        .route("/api/admin/v1/{*rest}", any(not_found))
}

/// The configured token, or `None` when the API is off. Read per request so it can be enabled without a code change.
fn token() -> Option<String> {
    let value = std::env::var("ADMIN_API_TOKEN").ok()?;
    let value = value.trim();
    (value.chars().count() >= MIN_TOKEN_CHARS).then(|| value.to_owned())
}

fn reply(status: StatusCode, body: Value) -> Response {
    let mut response = (status, Json(body)).into_response();
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, "private, no-store".parse().unwrap());
    headers.insert("cloudflare-cdn-cache-control", "no-store".parse().unwrap());
    headers.insert(header::X_CONTENT_TYPE_OPTIONS, "nosniff".parse().unwrap());
    response
}

fn error(status: StatusCode, message: &str) -> Response {
    reply(status, json!({ "error": message }))
}

/// Past this gate the caller holds the token. Every failure is counted against the client address first.
fn authorize(state: &AppState, peer: SocketAddr, headers: &HeaderMap) -> Result<(), Response> {
    // Keyed on the socket peer, never a header a caller can invent: Caddy does not route this prefix.
    let Some(expected) = token() else {
        return Err(error(StatusCode::NOT_FOUND, "Not found"));
    };
    let key = format!("admin-api:{}", peer.ip());
    let window = Duration::from_secs(60);
    if state.limits.blocked(&key, FAILURES_PER_MINUTE, window) {
        let mut response = error(StatusCode::TOO_MANY_REQUESTS, "Too many failed attempts");
        response.headers_mut().insert(
            header::RETRY_AFTER,
            state
                .limits
                .retry_after(&key, window)
                .to_string()
                .parse()
                .unwrap(),
        );
        return Err(response);
    }
    let given = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .unwrap_or("");
    let matches: bool = expected.as_bytes().ct_eq(given.as_bytes()).into();
    if matches {
        return Ok(());
    }
    state.limits.allow(&key, FAILURES_PER_MINUTE, window);
    let mut response = error(StatusCode::UNAUTHORIZED, "A valid bearer token is required");
    response
        .headers_mut()
        .insert(header::WWW_AUTHENTICATE, "Bearer".parse().unwrap());
    Err(response)
}

macro_rules! gate {
    ($state:expr, $peer:expr, $headers:expr) => {
        if let Err(response) = authorize(&$state, $peer, &$headers) {
            return response;
        }
    };
}

fn limit(query: &HashMap<String, String>, default: usize) -> usize {
    query
        .get("limit")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(default)
        .clamp(1, MAX_ROWS)
}

async fn not_found(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    method: axum::http::Method,
) -> Response {
    gate!(state, peer, headers);
    if method != axum::http::Method::GET {
        return error(StatusCode::METHOD_NOT_ALLOWED, "This API is read-only");
    }
    error(StatusCode::NOT_FOUND, "Unknown endpoint")
}

async fn index(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    gate!(state, peer, headers);
    reply(
        StatusCode::OK,
        json!({
            "read_only": true,
            "endpoints": {
                "health": "uptime and workers",
                "tasks": "?status=waiting|running|done|failed|cancelled&limit=N",
                "queue": "worker limit and active tasks",
                "users": "accounts without secrets",
                "audit": "?limit=N&action=NAME",
                "ocr": "attempt log summary and the last attempts",
                "entities": "entity extraction attempts",
                "gallery": "photo scan counts",
                "fixity": "checksum status counts and problem files",
                "library": "catalogue counts",
            }
        }),
    )
}

async fn health(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    gate!(state, peer, headers);
    let queue = state.queue();
    reply(
        StatusCode::OK,
        json!({
            "uptime_seconds": state.started.elapsed().as_secs(),
            "workers": queue.workers(),
            "version": env!("CARGO_PKG_VERSION"),
        }),
    )
}

fn stat_name(stat: Stat) -> &'static str {
    match stat {
        Stat::Waiting => "waiting",
        Stat::Started => "running",
        Stat::Success | Stat::Ended => "done",
        Stat::Fail => "failed",
        Stat::Cancelled => "cancelled",
    }
}

fn task_json(task: &TaskView) -> Value {
    json!({
        "id": task.num,
        "name": task.name,
        "status": stat_name(task.stat),
        "progress": task.progress,
        "message": task.message,
        "error": task.error,
        "user": task.user,
        "added": task.added.to_rfc3339(),
        "started": task.started.map(|at| at.to_rfc3339()),
        "ended": task.ended.map(|at| at.to_rfc3339()),
        "hidden": task.hidden,
        "paused": task.paused,
        "scheduled": task.scheduled,
    })
}

async fn tasks(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    gate!(state, peer, headers);
    let wanted = query.get("status").map(String::as_str);
    let mut rows: Vec<Value> = state
        .queue()
        .tasks()
        .iter()
        .filter(|task| wanted.is_none_or(|status| stat_name(task.stat) == status))
        .map(task_json)
        .collect();
    rows.reverse();
    rows.truncate(limit(&query, 50));
    reply(StatusCode::OK, json!({ "tasks": rows }))
}

async fn queue(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    gate!(state, peer, headers);
    let queue = state.queue();
    let active: Vec<Value> = queue
        .tasks()
        .iter()
        .filter(|task| matches!(task.stat, Stat::Waiting | Stat::Started))
        .map(task_json)
        .collect();
    reply(
        StatusCode::OK,
        json!({ "workers": queue.workers(), "max_workers": crate::jobs::MAX_WORKERS, "active": active }),
    )
}

/// Runs a read-only query on a blocking thread and turns any failure into a 503 without the database error text.
async fn blocking<F>(work: F) -> Response
where
    F: FnOnce() -> Result<Value, rusqlite::Error> + Send + 'static,
{
    match tokio::task::spawn_blocking(work).await {
        Ok(Ok(value)) => reply(StatusCode::OK, value),
        Ok(Err(failure)) => {
            tracing::warn!(%failure, "admin api query failed");
            error(
                StatusCode::SERVICE_UNAVAILABLE,
                "The database could not be read",
            )
        }
        Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "Internal error"),
    }
}

async fn users(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    gate!(state, peer, headers);
    let app_db = state.app_db.clone();
    blocking(move || {
        let conn = crate::settings::open_read_only(&app_db)?;
        // Only whether a second factor is set is read, never the sealed secret or the recovery digests.
        let mut statement = conn.prepare(
            "SELECT u.id, u.name, COALESCE(u.email,''), COALESCE(u.role,0), COALESCE(u.locale,''),
                    (u.twofa_secret IS NOT NULL AND u.twofa_secret != ''),
                    COALESCE((SELECT sum(COALESCE(d.hit_count,1)) FROM downloads d WHERE d.user_id=u.id),0)
             FROM user u ORDER BY u.id",
        )?;
        let rows: Vec<Value> = statement
            .query_map([], |row| {
                Ok(json!({
                    "id": row.get::<_, i64>(0)?, "name": row.get::<_, String>(1)?,
                    "email": row.get::<_, String>(2)?, "role": row.get::<_, i64>(3)?,
                    "locale": row.get::<_, String>(4)?, "two_factor": row.get::<_, bool>(5)?,
                    "downloads": row.get::<_, i64>(6)?,
                }))
            })?
            .collect::<Result<_, _>>()?;
        Ok(json!({ "users": rows }))
    })
    .await
}

async fn audit(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    gate!(state, peer, headers);
    let app_db = state.app_db.clone();
    let rows = limit(&query, 50) as i64;
    let action = query.get("action").cloned();
    blocking(move || {
        let conn = crate::settings::open_read_only(&app_db)?;
        let mut statement = conn.prepare(
            "SELECT a.id, a.created, COALESCE(u.name,''), a.action, a.resource_type, COALESCE(a.resource_id,''),
                    COALESCE(a.details,''), COALESCE(a.ip_address,'')
             FROM audit_log a LEFT JOIN user u ON u.id = a.user_id
             WHERE (?1 IS NULL OR a.action = ?1)
             ORDER BY a.created DESC, a.id DESC LIMIT ?2",
        )?;
        let list: Vec<Value> = statement
            .query_map(rusqlite::params![action, rows], |row| {
                Ok(json!({
                    "id": row.get::<_, i64>(0)?, "at": row.get::<_, Option<String>>(1)?,
                    "user": row.get::<_, String>(2)?, "action": row.get::<_, String>(3)?,
                    "resource_type": row.get::<_, String>(4)?, "resource_id": row.get::<_, String>(5)?,
                    "details": row.get::<_, String>(6)?, "ip": row.get::<_, String>(7)?,
                }))
            })?
            .collect::<Result<_, _>>()?;
        Ok(json!({ "audit": list }))
    })
    .await
}

/// The last `rows` lines of a JSONL attempt log, newest first, malformed lines skipped.
fn tail_jsonl(path: &Path, rows: usize) -> Vec<Value> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    text.lines()
        .rev()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .take(rows)
        .collect()
}

async fn ocr(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    gate!(state, peer, headers);
    let cache = state.ocr_cache_directory.clone();
    let rows = limit(&query, 20);
    match tokio::task::spawn_blocking(move || {
        let recent = ocr_stats::log_path(&cache)
            .map(|path| tail_jsonl(&path, rows))
            .unwrap_or_default();
        json!({ "recent_attempts": recent })
    })
    .await
    {
        Ok(value) => reply(StatusCode::OK, value),
        Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "Internal error"),
    }
}

async fn entities(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    gate!(state, peer, headers);
    let cache = state.ocr_cache_directory.clone();
    let rows = limit(&query, 20);
    match tokio::task::spawn_blocking(move || {
        let path = entity_stats::log_path(&cache);
        let all = path
            .as_deref()
            .map(entity_stats::read_log)
            .unwrap_or_default();
        let failed = all
            .iter()
            .filter(|a| matches!(a.outcome, entity_stats::Outcome::Failed))
            .count();
        let recent = path.map(|path| tail_jsonl(&path, rows)).unwrap_or_default();
        json!({ "attempts": all.len(), "failed": failed, "recent_attempts": recent })
    })
    .await
    {
        Ok(value) => reply(StatusCode::OK, value),
        Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "Internal error"),
    }
}

async fn gallery(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    gate!(state, peer, headers);
    let app_db = state.app_db.clone();
    blocking(move || {
        let conn = crate::settings::open_read_only(&app_db)?;
        let count = |sql: &str| {
            conn.query_row(sql, [], |row| row.get::<_, i64>(0))
                .unwrap_or(0)
        };
        Ok(json!({
            "files_scanned": count("SELECT count(*) FROM scans"),
            "files_complete": count("SELECT count(*) FROM scans WHERE done >= pages"),
            "pages_scanned": count("SELECT COALESCE(sum(done),0) FROM scans"),
            "photos": count("SELECT count(*) FROM photos"),
            "books_with_photos": count("SELECT count(DISTINCT book) FROM photos"),
        }))
    })
    .await
}

async fn fixity(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    gate!(state, peer, headers);
    let app_db = state.app_db.clone();
    blocking(move || {
        let conn = crate::settings::open_read_only(&app_db)?;
        let mut by_status = serde_json::Map::new();
        let mut statement =
            conn.prepare("SELECT status, count(*) FROM fixity_file GROUP BY status")?;
        for row in statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })? {
            let (status, count) = row?;
            by_status.insert(status, json!(count));
        }
        let mut statement = conn.prepare(
            "SELECT book_id, format, status, kind, verified_at FROM fixity_file
             WHERE status != 'ok' OR kind != 'ok' ORDER BY book_id LIMIT 100",
        )?;
        let problems: Vec<Value> = statement
            .query_map([], |row| {
                Ok(
                    json!({ "book": row.get::<_, i64>(0)?, "format": row.get::<_, String>(1)?,
                           "status": row.get::<_, String>(2)?, "kind": row.get::<_, String>(3)?,
                           "verified_at": row.get::<_, String>(4)? }),
                )
            })?
            .collect::<Result<_, _>>()?;
        let oldest: Option<String> =
            conn.query_row("SELECT min(verified_at) FROM fixity_file", [], |row| {
                row.get(0)
            })?;
        Ok(json!({ "by_status": by_status, "oldest_verification": oldest, "problems": problems }))
    })
    .await
}

async fn library(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    gate!(state, peer, headers);
    let settings = match state.settings().await {
        Ok(settings) => settings,
        Err(failure) => {
            tracing::warn!(%failure, "admin api: settings could not be read");
            return error(
                StatusCode::SERVICE_UNAVAILABLE,
                "Settings could not be read",
            );
        }
    };
    let metadata = settings.metadata_db();
    blocking(move || {
        let conn = crate::settings::open_read_only(&metadata)?;
        let count = |sql: &str| conn.query_row(sql, [], |row| row.get::<_, i64>(0));
        Ok(json!({
            "books": count("SELECT count(*) FROM books")?,
            "authors": count("SELECT count(*) FROM authors")?,
            "tags": count("SELECT count(*) FROM tags")?,
            "series": count("SELECT count(*) FROM series")?,
            "pdf_files": count("SELECT count(*) FROM data WHERE format = 'PDF'")?,
            "epub_files": count("SELECT count(*) FROM data WHERE format = 'EPUB'")?,
        }))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_short_or_missing_token_turns_the_api_off() {
        // The token is process-wide, so one test owns every assertion about it.
        // SAFETY: no other test in this binary reads or writes ADMIN_API_TOKEN.
        unsafe { std::env::remove_var("ADMIN_API_TOKEN") };
        assert!(token().is_none());
        unsafe { std::env::set_var("ADMIN_API_TOKEN", "too-short") };
        assert!(token().is_none());
        unsafe { std::env::set_var("ADMIN_API_TOKEN", format!("  {}  ", "x".repeat(32))) };
        assert_eq!(token().as_deref(), Some("x".repeat(32).as_str()));
        unsafe { std::env::remove_var("ADMIN_API_TOKEN") };
    }

    #[test]
    fn a_list_limit_is_clamped_to_the_cap() {
        let query = |value: &str| HashMap::from([("limit".to_owned(), value.to_owned())]);
        assert_eq!(limit(&query("5"), 50), 5);
        assert_eq!(limit(&query("0"), 50), 1);
        assert_eq!(limit(&query("100000"), 50), MAX_ROWS);
        assert_eq!(limit(&query("abc"), 50), 50);
        assert_eq!(limit(&HashMap::new(), 50), 50);
    }
}
