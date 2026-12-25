//! Session-scoped data for the Astro administration pages. Only admins receive users, jobs and seeder data.
use crate::admin::{ROLE_ADMIN, require_admin};
use crate::{AppState, authdb, session, torrent_admin, twofa};
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use std::sync::Arc;

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/admin/dashboard", get(dashboard))
        .route("/admin/alive", get(alive))
}

#[derive(serde::Serialize)]
struct UserRow {
    id: i64,
    name: String,
    email: String,
    role: i64,
    downloads: i64,
}

async fn dashboard(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let mut response = match data(&state, &headers).await {
        Ok(value) => Json(value).into_response(),
        Err(status) => status.into_response(),
    };
    let out = response.headers_mut();
    out.insert("cache-control", "private, no-store".parse().unwrap());
    out.insert("cloudflare-cdn-cache-control", "no-store".parse().unwrap());
    out.insert("vary", "Cookie, Accept-Language".parse().unwrap());
    response
}

async fn data(state: &Arc<AppState>, headers: &HeaderMap) -> Result<serde_json::Value, StatusCode> {
    let unavailable = StatusCode::SERVICE_UNAVAILABLE;
    let settings = state.settings().await.map_err(|_| unavailable)?;
    let Ok(session::Who::User(access)) = session::identify(state, &settings, headers).await else {
        return Err(StatusCode::UNAUTHORIZED);
    };
    let admin = access.role & ROLE_ADMIN != 0;
    let app_db = state.app_db.clone();
    let id = access.id;
    let (name, details) = tokio::task::spawn_blocking(move || {
        let name = authdb::user_name(&app_db, id)
            .map_err(|_| unavailable)?
            .ok_or(StatusCode::UNAUTHORIZED)?;
        let details = if admin {
            let users = load_users(&app_db).map_err(|error| {
                tracing::error!(%error, "loading dashboard users");
                unavailable
            })?;
            let pending_changes = crate::agent_changes::pending_count(&app_db).unwrap_or(0);
            let open_reports = crate::reports::open_count(&app_db).unwrap_or(0);
            Some((
                users,
                torrent_admin::entries(&app_db).into_iter().next(),
                pending_changes,
                open_reports,
            ))
        } else {
            None
        };
        Ok::<_, StatusCode>((name, details))
    })
    .await
    .map_err(|_| unavailable)??;
    let mut value = serde_json::json!({
        "name": name, "instance": settings.title, "locale": twofa::locale(headers),
        "admin": admin, "edit": crate::whoami::can_edit(access.role),
    });
    if let Some((users, newest, pending_changes, open_reports)) = details {
        let secret = state.secret(&settings);
        let now = twofa::now();
        let token = session::session_csrf(headers, &secret, now)
            .ok()
            .flatten()
            .ok_or(StatusCode::UNAUTHORIZED)?;
        let torrent = if let Some(entry) = newest {
            let seeder = crate::seeder::fetch().await;
            Some(serde_json::json!({
                "state": torrent_admin::seeding_cell(&seeder, &entry.infohash),
                "entry": entry,
            }))
        } else {
            None
        };
        value["dashboard"] = serde_json::json!({
            "users": users, "torrent": torrent, "csrf": session::csrf_token(&secret, &token, now),
            "upload_formats": settings.upload_formats, "workers": state.queue().workers(),
            "max_workers": crate::jobs::MAX_WORKERS, "pending_changes": pending_changes,
            "open_reports": open_reports,
        });
    }
    Ok(value)
}

async fn alive(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(response) = require_admin(
        &state,
        &headers,
        "/admin/alive",
        (
            "Only administrators can use this endpoint.",
            "Tidak diizinkan.",
        ),
    )
    .await
    {
        return *response;
    }
    StatusCode::OK.into_response()
}

fn load_users(app_db: &std::path::Path) -> rusqlite::Result<Vec<UserRow>> {
    let connection = crate::settings::open_read_only(app_db)?;
    let mut statement = connection.prepare(
        "SELECT u.id,u.name,COALESCE(u.email,''),COALESCE(u.role,0),
                COALESCE((SELECT sum(COALESCE(d.hit_count,1)) FROM downloads d WHERE d.user_id=u.id),0)
         FROM user u ORDER BY u.name COLLATE NOCASE",
    )?;
    statement
        .query_map([], |row| {
            Ok(UserRow {
                id: row.get(0)?,
                name: row.get(1)?,
                email: row.get(2)?,
                role: row.get(3)?,
                downloads: row.get(4)?,
            })
        })?
        .collect()
}
