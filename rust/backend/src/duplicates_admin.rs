//! Read-only duplicate groups, dismiss/undismiss, and scan enqueue for `/duplicates`.
//!
//! Resolution preview/execute remains Flask-owned until its backup and deletion behavior is ported against the Rust book
//! cleanup. Scan writes use `duplicate_index.rs` and the in-process queue.

use crate::admin::{ROLE_ADMIN, require_admin};
use crate::download::escape_html as e;
use crate::duplicate_index::{DuplicateScanJob, groups};
use crate::twofa::page as response_page;
use crate::twofa::{csrf_ok, now, parse_form};
use crate::{AppState, auth_page, authdb};
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use rusqlite::params;
use serde_json::json;
use std::sync::Arc;

const ROLE_EDIT: i64 = 1 << 3;
const FORBIDDEN: (&str, &str) = (
    "You need edit permission to manage duplicate books.",
    "Anda perlu izin edit untuk mengelola buku duplikat.",
);

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/duplicates", get(page))
        .route("/duplicates/status", get(status))
        .route("/duplicates/trigger-scan", post(scan))
        .route("/duplicates/dismiss/{hash}", post(dismiss))
        .route("/duplicates/undismiss/{hash}", post(undismiss))
        .route("/duplicates/invalidate-cache", post(invalidate))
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

async fn editor(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    next: &str,
) -> Result<crate::admin::Admin, Box<Response>> {
    let admin = require_admin(state, headers, next, FORBIDDEN).await?;
    if admin.id == 0 || (admin.settings.guest_role & (ROLE_ADMIN | ROLE_EDIT)) == 0 {
        return Err(Box::new(response_page(
            auth_page::notice_page(
                &admin.settings.title,
                admin.locale,
                "403",
                FORBIDDEN.0,
                Some(("/", "Home")),
            ),
            StatusCode::FORBIDDEN,
        )));
    }
    Ok(admin)
}

fn html(body: String) -> Response {
    let mut response = body.into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    response
}

async fn page(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let admin = match editor(&state, &headers, "/duplicates").await {
        Ok(a) => a,
        Err(r) => return *r,
    };
    let groups = match load_groups(&state, admin.id).await {
        Ok(groups) => groups,
        Err(error) => {
            return json_response(StatusCode::INTERNAL_SERVER_ERROR, json!({"error":error}));
        }
    };
    let csrf = crate::admin::csrf_value(&admin, &headers);
    let mut body = format!(
        "<h1 class=\"plain-title\">{}</h1><input type=\"hidden\" id=\"dup_csrf\" value=\"{}\"><div class=\"plain-actions\"><form method=\"post\" action=\"/duplicates/trigger-scan\"><input type=\"hidden\" name=\"csrf_token\" value=\"{}\"><button type=\"submit\">{}</button></form><span class=\"plain-badge\">{} unresolved</span></div>",
        e(if admin.locale.starts_with("en") {
            "Duplicate Books"
        } else {
            "Buku Duplikat"
        }),
        e(&csrf),
        e(&csrf),
        e(if admin.locale.starts_with("en") {
            "Scan now"
        } else {
            "Pindai sekarang"
        }),
        groups.len()
    );
    body.push_str("<div class=\"plain-section\"><div class=\"plain-grid\">");
    for group in &groups {
        let hash = group["group_hash"].as_str().unwrap_or("");
        body.push_str(&format!("<article><h2>{}</h2><p>{} · {} books</p><form method=\"post\" action=\"/duplicates/dismiss/{}\"><input type=\"hidden\" name=\"csrf_token\" value=\"{}\"><button type=\"submit\">{}</button></form><p>{:?}</p></article>",e(group["title"].as_str().unwrap_or("")),e(group["author"].as_str().unwrap_or("")),group["count"].as_i64().unwrap_or(0),e(hash),e(&csrf),e(if admin.locale.starts_with("en"){"Dismiss"}else{"Sembunyikan"}),group["book_ids"]));
    }
    body.push_str("</div></div>");
    html(auth_page::layout(
        &admin.settings.title,
        admin.locale,
        "Duplicates",
        &body,
        None,
        Some(&admin.name),
    ))
}

async fn load_groups(state: &Arc<AppState>, user: i64) -> Result<Vec<serde_json::Value>, String> {
    let settings = state.settings().await?;
    let app = state.app_db.clone();
    let metadata = settings.metadata_db();
    tokio::task::spawn_blocking(move || groups(&app, &metadata, Some(user)))
        .await
        .map_err(|e| e.to_string())?
}

async fn status(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let admin = match editor(&state, &headers, "/duplicates/status").await {
        Ok(a) => a,
        Err(r) => return *r,
    };
    match load_groups(&state, admin.id).await {
        Ok(groups) => json_response(
            StatusCode::OK,
            json!({"success":true,"enabled":true,"count":groups.len(),"preview":groups.iter().take(3).map(|g|json!({"title":g["title"],"author":g["author"],"count":g["count"],"hash":g["group_hash"]})).collect::<Vec<_>>()}),
        ),
        Err(e) => json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"success":false,"error":e}),
        ),
    }
}

async fn scan(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Bytes) -> Response {
    let admin = match editor(&state, &headers, "/duplicates").await {
        Ok(a) => a,
        Err(r) => return *r,
    };
    let form = parse_form(&String::from_utf8_lossy(&body));
    if !csrf_ok(&state, &headers, &form, &admin.secret, now()).await {
        return json_response(
            StatusCode::BAD_REQUEST,
            json!({"success":false,"message":"CSRF token missing"}),
        );
    }
    let settings = match state.settings().await {
        Ok(s) => s,
        Err(e) => {
            return json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"success":false,"error":e}),
            );
        }
    };
    if state
        .queue()
        .tasks()
        .iter()
        .any(|t| t.name == "Duplicate scan" && !t.stat.dead())
    {
        return json_response(
            StatusCode::CONFLICT,
            json!({"success":false,"message":"Duplicate scan already running"}),
        );
    }
    let job = DuplicateScanJob {
        app_db: state.app_db.clone(),
        metadata_db: settings.metadata_db(),
    };
    let id = state.queue().add(Some(&admin.name), job, false);
    json_response(
        StatusCode::OK,
        json!({"success":true,"queued":true,"message":"Duplicate scan queued","task_id":id}),
    )
}

async fn dismiss(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(hash): Path<String>,
    body: Bytes,
) -> Response {
    change_dismiss(state, headers, hash, body, true).await
}
async fn undismiss(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(hash): Path<String>,
    body: Bytes,
) -> Response {
    change_dismiss(state, headers, hash, body, false).await
}
async fn change_dismiss(
    state: Arc<AppState>,
    headers: HeaderMap,
    hash: String,
    body: Bytes,
    add: bool,
) -> Response {
    let admin = match editor(&state, &headers, "/duplicates").await {
        Ok(a) => a,
        Err(r) => return *r,
    };
    let form = parse_form(&String::from_utf8_lossy(&body));
    if !csrf_ok(&state, &headers, &form, &admin.secret, now()).await {
        return json_response(
            StatusCode::BAD_REQUEST,
            json!({"success":false,"error":"csrf"}),
        );
    }
    let app = state.app_db.clone();
    let uid = admin.id;
    let result=tokio::task::spawn_blocking(move||{let c=authdb::open(&app).map_err(|e|e.to_string())?;if add{c.execute("INSERT OR IGNORE INTO dismissed_duplicate_group (user_id,group_hash,dismissed_at) VALUES (?1,?2,datetime('now'))",params![uid,hash]).map_err(|e|e.to_string())?;}else{c.execute("DELETE FROM dismissed_duplicate_group WHERE user_id=?1 AND group_hash=?2",params![uid,hash]).map_err(|e|e.to_string())?;}Ok::<_,String>(())}).await;
    match result {
        Ok(Ok(())) => json_response(StatusCode::OK, json!({"success":true})),
        _ => json_response(StatusCode::INTERNAL_SERVER_ERROR, json!({"success":false})),
    }
}

async fn invalidate(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let admin = match editor(&state, &headers, "/duplicates").await {
        Ok(a) => a,
        Err(r) => return *r,
    };
    let _ = admin;
    let app = state.app_db.clone();
    let _=tokio::task::spawn_blocking(move||{if let Ok(c)=authdb::open(&app){let _=c.execute("INSERT INTO duplicate_index_cache (id,scan_pending) VALUES (1,1) ON CONFLICT(id) DO UPDATE SET scan_pending=1",[]);}}).await;
    json_response(
        StatusCode::OK,
        json!({"success":true,"message":"Cache invalidated"}),
    )
}
