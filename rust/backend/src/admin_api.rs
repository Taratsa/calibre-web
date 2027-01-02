//! `/api/admin/v1/*`: an operator/agent API authenticated by bearer tokens.
//!
//! It exists so a person or an agent can inspect the running system (queue, task messages, OCR and entity speed, audit
//! trail, fixity, gallery, the user list without secrets) and propose book metadata edits without a browser session,
//! which Cloudflare's challenge and Turnstile make impossible for scripts. Properties that keep it safe to leave on:
//! - Keys are created by a signed-in administrator at `/admin/agent-access` (`agent_keys.rs`; stored only as SHA-256
//!   hashes, revocable). The static `ADMIN_API_TOKEN` environment variable (32+ characters) still works as an ops
//!   fallback. With neither a key nor the variable the API is off: every route answers 404 (not 401), so its
//!   existence is not advertised.
//! - Status reads are GET only and read-only. Writes only stage metadata or file proposals;
//!   nothing in `metadata.db` changes until a signed-in administrator approves it
//!   at `/admin/agent-changes` (see `agent_changes.rs`). There is no delete endpoint, and a proposal cannot clear a field.
//! - The token is compared in constant time for the environment token and by hash lookup for stored keys; wrong or
//!   missing credentials are limited to 60 a minute per client address (the API is meant for internal tooling), after
//!   which the answer is 429 even for the right token, so a guessing run cannot be confirmed.
//! - No secret is ever returned: no password hash, 2FA secret, recovery code, session, `.key`, SMTP password, API key
//!   token or hash, or OAuth field. User rows carry id, name, e-mail, role and counts only.
//! - The host Caddy routes `/api/admin/v1/*` to this backend (`@rust_admin_api`); otherwise it is reachable on the
//!   Docker network (`calibre-web-automated:8084`) or through `docker exec`. Every response is `private, no-store`.

use crate::jobs::{Stat, TaskView};
use crate::{AppState, entity_stats, ocr_stats};
use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{ConnectInfo, DefaultBodyLimit, Path as PathParam, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use subtle::ConstantTimeEq;

const MIN_TOKEN_CHARS: usize = 32;
/// The API is for internal tooling: failed credentials get 60 tries a minute per client address, proposals 1,200 an
/// hour, so a script with a valid key is never throttled in practice.
const FAILURES_PER_MINUTE: usize = 60;
const PROPOSALS_PER_HOUR: usize = 1_200;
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
        .route("/api/admin/v1/books", read_only(books))
        .route("/api/admin/v1/books/{id}", read_only(book))
        .route(
            "/api/admin/v1/books/{id}/changes",
            post(propose).fallback(not_found),
        )
        .route(
            "/api/admin/v1/books/{id}/replacements/{format}",
            post(replace_file).fallback(not_found),
        )
        .route(
            "/api/admin/v1/clippings",
            post(propose_clipping)
                .fallback(not_found)
                .layer(DefaultBodyLimit::max(
                    crate::clippings::MAX_DOCUMENT_BYTES + 64 * 1024,
                )),
        )
        .route(
            "/api/admin/v1/clippings/media",
            post(clipping_image)
                .fallback(not_found)
                .layer(DefaultBodyLimit::max(
                    crate::clipping_media::MAX_UPLOAD_BYTES,
                )),
        )
        .route("/api/admin/v1/changes", read_only(changes))
        .route("/api/admin/v1/changes/{id}", read_only(change))
        .route("/api/admin/v1/{*rest}", any(not_found))
}

/// The static `ADMIN_API_TOKEN` environment variable, or `None`. Read per request so it can be rotated without a
/// code change. Dashboard keys (`agent_keys.rs`) work in addition to it.
pub fn env_token() -> Option<String> {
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

/// The rate-limit bucket: the real client address when the proxy tells us (`Cf-Connecting-Ip`/`X-Forwarded-For`,
/// overwritten by Caddy for direct peers), else the socket peer.
fn client_key(peer: SocketAddr, headers: &HeaderMap) -> String {
    let ip = crate::twofa::client_ip(headers);
    if ip.is_empty() {
        peer.ip().to_string()
    } else {
        ip
    }
}

/// Past this gate the caller holds a valid bearer token: a stored dashboard key (`agent_keys.rs`) or the static
/// `ADMIN_API_TOKEN`. With neither configured the API is off and every request is 404.
async fn authorize(
    state: &Arc<AppState>,
    peer: SocketAddr,
    headers: &HeaderMap,
) -> Result<(), Response> {
    let env = env_token();
    if env.is_none() {
        let app_db = state.app_db.clone();
        let active = tokio::task::spawn_blocking(move || crate::agent_keys::active_count(&app_db))
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or(0);
        if active == 0 {
            return Err(error(StatusCode::NOT_FOUND, "Not found"));
        }
    }
    let key = format!("admin-api:{}", client_key(peer, headers));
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
        .map(str::trim)
        .unwrap_or("");
    let env_matches = !given.is_empty()
        && env
            .as_deref()
            .is_some_and(|expected| expected.as_bytes().ct_eq(given.as_bytes()).into());
    if env_matches {
        return Ok(());
    }
    if !given.is_empty() {
        let token = given.to_owned();
        let app_db = state.app_db.clone();
        let key_matches =
            tokio::task::spawn_blocking(move || crate::agent_keys::verify(&app_db, &token))
                .await
                .ok()
                .and_then(Result::ok)
                .flatten()
                .is_some();
        if key_matches {
            return Ok(());
        }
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
        if let Err(response) = authorize(&$state, $peer, &$headers).await {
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
        return error(StatusCode::METHOD_NOT_ALLOWED, "Method not allowed");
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
            "auth": "Authorization: Bearer <key from /admin/agent-access, or ADMIN_API_TOKEN>",
            "writes": "metadata and file replacement proposals only; a superadmin must approve them at /admin/agent-changes",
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
                "books": "?q=<title|author|id>&limit=N — editable book metadata",
                "book": "books/<id> — one book's metadata",
                "propose": "POST books/<id>/changes {\"changes\":{field:value},\"note\":\"...\"} — pending superadmin approval; no delete or clear",
                "replacement": "POST books/<id>/replacements/<pdf|epub>?note=... — raw file bytes, existing format only, max 180 MiB, individual approval required",
                "clipping_image": "POST clippings/media — raw JPEG/PNG/WebP/BMP bytes (max 10 MiB), stored as WebP; returns the Markdown to put in a clipping body",
                "clipping": "POST clippings {\"clipping\":{\"title\":...,\"body\":\"markdown\",\"publication\",\"date\",\"issue\",\"page\",\"authors\":[],\"tags\":[],\"language\",\"source_url\",\"status\":\"draft|published\"},\"note\":\"...\"} — new entry, pending superadmin approval",
                "changes": "?status=pending|applying|applied|rejected|failed&book_id=N&limit=N",
                "change": "changes/<id>",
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

enum ProposeOutcome {
    Created(Value),
    NotFound,
}

async fn metadata_settings(state: &Arc<AppState>) -> Result<crate::settings::Settings, Response> {
    state
        .settings()
        .await
        .map(|settings| (*settings).clone())
        .map_err(|failure| {
            tracing::warn!(%failure, "admin api: settings could not be read");
            error(
                StatusCode::SERVICE_UNAVAILABLE,
                "Settings could not be read",
            )
        })
}

async fn books(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    gate!(state, peer, headers);
    let settings = match metadata_settings(&state).await {
        Ok(settings) => settings,
        Err(response) => return response,
    };
    let metadata = settings.metadata_db();
    let q = query.get("q").cloned().unwrap_or_default();
    if q.chars().count() > 200 {
        return error(StatusCode::BAD_REQUEST, "q must be at most 200 characters");
    }
    let rows = limit(&query, 20).min(100);
    blocking(move || {
        let conn = crate::settings::open_read_only(&metadata)?;
        let ids = crate::agent_changes::search(&conn, &q, rows)?;
        let mut books = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(book) = crate::agent_changes::read_book(&conn, id)? {
                books.push(book);
            }
        }
        Ok(json!({ "books": books }))
    })
    .await
}

async fn book(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    PathParam(id): PathParam<i64>,
) -> Response {
    gate!(state, peer, headers);
    let settings = match metadata_settings(&state).await {
        Ok(settings) => settings,
        Err(response) => return response,
    };
    let metadata = settings.metadata_db();
    match tokio::task::spawn_blocking(move || -> Result<Option<Value>, rusqlite::Error> {
        let conn = crate::settings::open_read_only(&metadata)?;
        crate::agent_changes::read_book(&conn, id)
    })
    .await
    {
        Ok(Ok(Some(book))) => reply(StatusCode::OK, json!({ "book": book })),
        Ok(Ok(None)) => error(StatusCode::NOT_FOUND, "Book not found"),
        Ok(Err(failure)) => {
            tracing::warn!(%failure, "admin api book query failed");
            error(
                StatusCode::SERVICE_UNAVAILABLE,
                "The database could not be read",
            )
        }
        Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "Internal error"),
    }
}

/// Authenticate before reading the raw file; never buffer the whole request in memory.
async fn replace_file(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    PathParam((book, format)): PathParam<(i64, String)>,
    Query(query): Query<HashMap<String, String>>,
    body: axum::body::Body,
) -> Response {
    use crate::agent_files::{self, Refusal};
    use futures_util::StreamExt;
    use tokio::io::AsyncWriteExt;
    gate!(state, peer, headers);
    let format = format.to_ascii_uppercase();
    if !matches!(format.as_str(), "PDF" | "EPUB") {
        return error(StatusCode::BAD_REQUEST, "Only PDF and EPUB are supported");
    }
    let note = query.get("note").map_or("", |n| n.trim()).to_owned();
    if note.chars().count() > crate::agent_changes::MAX_NOTE_CHARS
        || note.chars().any(char::is_control)
    {
        return error(StatusCode::BAD_REQUEST, "Invalid note");
    }
    let rate_key = format!("admin-api-proposals:{}", client_key(peer, &headers));
    if !state
        .limits
        .allow(&rate_key, PROPOSALS_PER_HOUR, Duration::from_secs(3600))
    {
        return error(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many change proposals; try again later",
        );
    }
    let settings = match metadata_settings(&state).await {
        Ok(settings) => settings,
        Err(response) => return response,
    };
    static UPLOADS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
    let Ok(permit) = UPLOADS.try_acquire() else {
        return error(StatusCode::TOO_MANY_REQUESTS, "Replacement uploads busy");
    };
    let db = state.app_db.clone();
    let dir = agent_files::directory(&db);
    let unavailable = || {
        error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Replacement storage unavailable",
        )
    };
    let Ok(Ok((file, mut writer))) = tokio::task::spawn_blocking(move || -> std::io::Result<_> {
        std::fs::create_dir_all(&dir)?;
        let file = tempfile::NamedTempFile::new_in(dir)?;
        let writer = tokio::fs::File::from_std(file.reopen()?);
        Ok((file, writer))
    })
    .await
    else {
        return unavailable();
    };
    let mut stream = body.into_data_stream();
    let mut bytes = 0;
    while let Some(chunk) = stream.next().await {
        let Ok(chunk) = chunk else {
            return error(StatusCode::BAD_REQUEST, "Incomplete upload");
        };
        bytes += chunk.len();
        if bytes > agent_files::MAX_BYTES {
            return error(StatusCode::PAYLOAD_TOO_LARGE, "Replacement exceeds 180 MiB");
        }
        if writer.write_all(&chunk).await.is_err() {
            return unavailable();
        }
    }
    if writer.flush().await.is_err() {
        return unavailable();
    }
    drop(writer);
    match tokio::task::spawn_blocking(move || {
        let _permit = permit;
        agent_files::stage(&db, &settings, book, &format, &note, file)
    })
    .await
    {
        Ok(Ok(value)) => reply(StatusCode::CREATED, value),
        Ok(Err(e)) => match e.downcast_ref::<Refusal>() {
            Some(reason) => error(
                match reason {
                    Refusal::Missing => StatusCode::NOT_FOUND,
                    Refusal::Full => StatusCode::INSUFFICIENT_STORAGE,
                    _ => StatusCode::BAD_REQUEST,
                },
                &reason.to_string(),
            ),
            None => {
                tracing::warn!(%e, book, "replacement staging failed");
                unavailable()
            }
        },
        Err(_) => unavailable(),
    }
}

async fn propose(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    PathParam(id): PathParam<i64>,
    body: Bytes,
) -> Response {
    gate!(state, peer, headers);
    let rate_key = format!("admin-api-proposals:{}", client_key(peer, &headers));
    let window = Duration::from_secs(3600);
    if state.limits.blocked(&rate_key, PROPOSALS_PER_HOUR, window) {
        return error(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many change proposals; try again later",
        );
    }
    if body.len() > crate::agent_changes::MAX_BODY_BYTES {
        return error(StatusCode::PAYLOAD_TOO_LARGE, "Request body is too large");
    }
    let Ok(payload) = serde_json::from_slice::<Value>(&body) else {
        return error(StatusCode::BAD_REQUEST, "Request body must be JSON");
    };
    let Some(object) = payload.as_object() else {
        return error(
            StatusCode::BAD_REQUEST,
            "Request body must be a JSON object",
        );
    };
    if let Some(unknown) = object
        .keys()
        .find(|key| !matches!(key.as_str(), "changes" | "note"))
    {
        return error(
            StatusCode::BAD_REQUEST,
            &format!("unknown request field '{unknown}' (only 'changes' and 'note' are accepted)"),
        );
    }
    let Some(changes_value) = object.get("changes") else {
        return error(StatusCode::BAD_REQUEST, "'changes' is required");
    };
    let changes = match crate::agent_changes::canonicalize(changes_value) {
        Ok(changes) => changes,
        Err(message) => return error(StatusCode::BAD_REQUEST, &message),
    };
    let note = match note_of(object.get("note")) {
        Ok(note) => note,
        Err(message) => return error(StatusCode::BAD_REQUEST, message),
    };
    let settings = match metadata_settings(&state).await {
        Ok(settings) => settings,
        Err(response) => return response,
    };
    let metadata = settings.metadata_db();
    let app_db = state.app_db.clone();
    let outcome =
        tokio::task::spawn_blocking(move || -> Result<ProposeOutcome, rusqlite::Error> {
            let conn = crate::settings::open_read_only(&metadata)?;
            if crate::agent_changes::read_book(&conn, id)?.is_none() {
                return Ok(ProposeOutcome::NotFound);
            }
            drop(conn);
            let proposal = crate::agent_changes::create(&app_db, id, &changes, &note)?;
            Ok(ProposeOutcome::Created(json!({
                "id": proposal,
                "book_id": id,
                "status": "pending",
                "changes": changes,
                "note": note,
            })))
        })
        .await;
    match outcome {
        Ok(Ok(ProposeOutcome::Created(value))) => {
            state.limits.allow(&rate_key, PROPOSALS_PER_HOUR, window);
            reply(StatusCode::CREATED, value)
        }
        Ok(Ok(ProposeOutcome::NotFound)) => error(StatusCode::NOT_FOUND, "Book not found"),
        Ok(Err(failure)) => {
            tracing::warn!(%failure, "admin api proposal failed");
            error(
                StatusCode::SERVICE_UNAVAILABLE,
                "The database could not be read",
            )
        }
        Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "Internal error"),
    }
}

/// `POST /api/admin/v1/clippings/media`: an image for a later clipping proposal, private until one is approved.
async fn clipping_image(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    gate!(state, peer, headers);
    let rate_key = format!("admin-api-proposals:{}", client_key(peer, &headers));
    let window = Duration::from_secs(3600);
    if !state.limits.allow(&rate_key, PROPOSALS_PER_HOUR, window) {
        return error(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many uploads; try again later",
        );
    }
    let app_db = state.app_db.clone();
    match tokio::task::spawn_blocking(move || crate::clipping_media::store(&app_db, &body, true))
        .await
    {
        Ok(Ok(name)) => {
            let url = crate::clipping_media::url(&name);
            let markdown = format!("![]({url})");
            reply(
                StatusCode::CREATED,
                json!({ "url": url, "markdown": markdown }),
            )
        }
        Ok(Err(crate::clipping_media::Refusal::Invalid(message))) => {
            error(StatusCode::BAD_REQUEST, message)
        }
        Ok(Err(crate::clipping_media::Refusal::Full)) => error(
            StatusCode::INSUFFICIENT_STORAGE,
            "Too many images are waiting for approval",
        ),
        other => {
            tracing::warn!(?other, "admin api clipping image failed");
            error(
                StatusCode::SERVICE_UNAVAILABLE,
                "The image could not be stored",
            )
        }
    }
}

/// `POST /api/admin/v1/clippings`: propose a new clipping (`book_id` 0 in the proposal table).
async fn propose_clipping(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    gate!(state, peer, headers);
    let rate_key = format!("admin-api-proposals:{}", client_key(peer, &headers));
    let window = Duration::from_secs(3600);
    if !state.limits.allow(&rate_key, PROPOSALS_PER_HOUR, window) {
        return error(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many change proposals; try again later",
        );
    }
    let Ok(Value::Object(payload)) = serde_json::from_slice::<Value>(&body) else {
        return error(
            StatusCode::BAD_REQUEST,
            "Request body must be a JSON object",
        );
    };
    if payload
        .keys()
        .any(|key| !matches!(key.as_str(), "clipping" | "note"))
    {
        return error(
            StatusCode::BAD_REQUEST,
            "only 'clipping' and 'note' are accepted",
        );
    }
    let note = match note_of(payload.get("note")) {
        Ok(note) => note,
        Err(message) => return error(StatusCode::BAD_REQUEST, message),
    };
    let app_db = state.app_db.clone();
    let outcome = tokio::task::spawn_blocking(move || {
        let proposed = payload.get("clipping").unwrap_or(&Value::Null);
        let changes = crate::clipping_media::canonicalize(&app_db, proposed)?;
        let id = crate::agent_changes::create(&app_db, 0, &changes, &note).map_err(|failure| {
            tracing::warn!(%failure, "admin api clipping proposal failed");
            String::new()
        })?;
        Ok::<_, String>(json!({ "id": id, "status": "pending", "changes": changes, "note": note }))
    })
    .await;
    match outcome {
        Ok(Ok(value)) => reply(StatusCode::CREATED, value),
        Ok(Err(message)) if !message.is_empty() => error(StatusCode::BAD_REQUEST, &message),
        _ => error(
            StatusCode::SERVICE_UNAVAILABLE,
            "The proposal could not be saved",
        ),
    }
}

fn note_of(value: Option<&Value>) -> Result<String, &'static str> {
    match value {
        None | Some(Value::Null) => Ok(String::new()),
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.chars().count() > crate::agent_changes::MAX_NOTE_CHARS {
                Err("note must be at most 500 characters")
            } else if trimmed.chars().any(char::is_control) {
                Err("note contains control characters")
            } else {
                Ok(trimmed.to_owned())
            }
        }
        Some(_) => Err("note must be a string"),
    }
}

async fn changes(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    gate!(state, peer, headers);
    let status = match query.get("status") {
        None => None,
        Some(value) if crate::agent_changes::STATUSES.contains(&value.as_str()) => {
            Some(value.clone())
        }
        Some(_) => {
            return error(
                StatusCode::BAD_REQUEST,
                "status must be one of: pending, applying, applied, rejected, failed",
            );
        }
    };
    let book_id = match query.get("book_id") {
        None => None,
        Some(value) => match value.parse::<i64>() {
            Ok(id) => Some(id),
            Err(_) => return error(StatusCode::BAD_REQUEST, "book_id must be an integer"),
        },
    };
    let rows = limit(&query, 50);
    let app_db = state.app_db.clone();
    blocking(move || {
        let list = crate::agent_changes::list(&app_db, status.as_deref(), book_id, rows)?;
        Ok(json!({ "changes": list }))
    })
    .await
}

async fn change(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    PathParam(id): PathParam<i64>,
) -> Response {
    gate!(state, peer, headers);
    let app_db = state.app_db.clone();
    match tokio::task::spawn_blocking(move || crate::agent_changes::get(&app_db, id)).await {
        Ok(Ok(Some(proposal))) => reply(StatusCode::OK, json!({ "change": proposal })),
        Ok(Ok(None)) => error(StatusCode::NOT_FOUND, "Change proposal not found"),
        Ok(Err(failure)) => {
            tracing::warn!(%failure, "admin api change query failed");
            error(
                StatusCode::SERVICE_UNAVAILABLE,
                "The database could not be read",
            )
        }
        Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "Internal error"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_short_or_missing_token_turns_the_api_off() {
        // The token is process-wide, so one test owns every assertion about it.
        // SAFETY: no other test in this binary reads or writes ADMIN_API_TOKEN.
        unsafe { std::env::remove_var("ADMIN_API_TOKEN") };
        assert!(env_token().is_none());
        unsafe { std::env::set_var("ADMIN_API_TOKEN", "too-short") };
        assert!(env_token().is_none());
        unsafe { std::env::set_var("ADMIN_API_TOKEN", format!("  {}  ", "x".repeat(32))) };
        assert_eq!(env_token().as_deref(), Some("x".repeat(32).as_str()));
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
