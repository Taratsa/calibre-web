//! Rust owner for `/admin`, `/admin/` and `/admin/view`.
//!
//! The dashboard is intentionally server-rendered. It does not run jobs itself; buttons post only to queue/action
//! routes that this Rust service actually implements.

use crate::admin::{ROLE_ADMIN, csrf_value, require_admin};
use crate::auth_page;
use crate::download::escape_html as e;
use crate::settings::Access;
use crate::twofa::{locale, redirect};
use crate::{AppState, authdb, session};
use axum::Router;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use std::sync::Arc;

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/admin", get(root))
        .route("/admin/", get(root))
        .route("/admin/view", get(view))
        .route("/admin/alive", get(alive))
}

#[derive(Debug)]
struct UserRow {
    id: i64,
    name: String,
    email: String,
    role: i64,
    downloads: i64,
}

fn page(body: String, status: StatusCode) -> Response {
    let mut response = (status, body).into_response();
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

async fn identity(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    next: &str,
) -> Result<(crate::settings::Settings, Access, String, Vec<u8>), Box<Response>> {
    let settings = state
        .settings()
        .await
        .map_err(|_| redirect(&format!("/login?next={}", encode(next)), None))?;
    let secret = state.secret(&settings);
    let access = match session::identify(state, &settings, headers).await {
        Ok(session::Who::User(access)) => access,
        _ => {
            return Err(Box::new(redirect(
                &format!("/login?next={}", encode(next)),
                None,
            )));
        }
    };
    let id = access.id;
    let app_db = state.app_db.clone();
    let name = tokio::task::spawn_blocking(move || authdb::user_name(&app_db, id))
        .await
        .ok()
        .and_then(Result::ok)
        .flatten()
        .unwrap_or_else(|| "Guest".to_owned());
    Ok(((*settings).clone(), access, name, secret))
}

fn encode(value: &str) -> String {
    form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

async fn root(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let (settings, access, name, secret) = match identity(&state, &headers, "/admin/view").await {
        Ok(identity) => identity,
        Err(response) => return *response,
    };
    if access.role & ROLE_ADMIN != 0 {
        return redirect("/admin/view", None);
    }
    let body = limited_body(&access, &settings, &name);
    page(
        auth_page::layout_htmx(
            &settings.title,
            locale(&headers),
            "Administration",
            &body,
            &name,
            &session_csrf(&headers, &secret),
            false,
        ),
        StatusCode::OK,
    )
}

fn session_csrf(headers: &HeaderMap, secret: &[u8]) -> String {
    session::session_csrf(headers, secret, crate::twofa::now())
        .ok()
        .flatten()
        .map(|value| session::csrf_token(secret, &value, crate::twofa::now()))
        .unwrap_or_default()
}

fn limited_body(access: &Access, _settings: &crate::settings::Settings, name: &str) -> String {
    let mut links = vec![("/tasks", "Tasks"), ("/me", "Profile")];
    if access.role & (1 << 3) != 0 {
        links.push(("/admin/books", "Manage Books"));
        links.push(("/duplicates", "Duplicates"));
    }
    let links = links
        .into_iter()
        .map(|(href, label)| format!("<li><a href=\"{href}\">{}</a></li>", e(label)))
        .collect::<String>();
    format!(
        "<h1 class=\"plain-title\">Administration</h1><p>{}, you do not have administrator access.</p><ul>{links}</ul>",
        e(name)
    )
}

async fn view(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let admin = match require_admin(
        &state,
        &headers,
        "/admin/view",
        (
            "Only administrators can view the dashboard.",
            "Hanya administrator yang dapat melihat dasbor.",
        ),
    )
    .await
    {
        Ok(admin) => admin,
        Err(response) => return *response,
    };
    let app_db = state.app_db.clone();
    let users = tokio::task::spawn_blocking(move || load_users(&app_db))
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default();
    let csrf = csrf_value(&admin, &headers);
    let notice = match query.get("rebuild").map(String::as_str) {
        Some("queued") => "Frontend rebuild requested; it starts after the daemon's next check.",
        Some("error") => "The rebuild request could not be written.",
        Some("csrf") => "The rebuild request was refused: the form expired. Try again.",
        _ => "",
    };
    let mut body = dashboard_body(&admin.settings, &users, &csrf);
    if !notice.is_empty() {
        body.insert_str(0, &format!("<p role=\"status\">{}</p>\n", e(notice)));
    }
    page(
        auth_page::layout_htmx(
            &admin.settings.title,
            admin.locale,
            "Administration",
            &body,
            &admin.name,
            &csrf,
            true,
        ),
        StatusCode::OK,
    )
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

fn dashboard_body(_settings: &crate::settings::Settings, users: &[UserRow], csrf: &str) -> String {
    let mut user_rows = String::new();
    for user in users {
        user_rows.push_str(&format!(
            "<tr><td><a href=\"/admin/user/{}\">{}</a></td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
            user.id,
            e(&user.name),
            e(&user.email),
            user.downloads,
            if user.role & ROLE_ADMIN != 0 { "On" } else { "Off" },
            if user.role & (1 << 2) != 0 { "On" } else { "Off" },
        ));
    }
    let jobs = [
        ("/ocr/scan", "Precompute OCR cache"),
        ("/analysis/run", "Compute text analysis"),
        ("/sentiment/run", "Compute sentence tone"),
        ("/fulltext/run", "Rebuild full-text index"),
        ("/ajax/updateThumbnails", "Refresh thumbnail cache"),
        ("/metadata_backup", "Back up metadata"),
    ]
    .into_iter()
    .map(|(path, label)| {
        format!(
            "<span class=\"job\"><button type=\"button\" hx-post=\"{path}\" hx-target=\"next .job-result\" hx-swap=\"innerHTML\" hx-confirm=\"{}?\">{}</button><output class=\"job-result\" aria-live=\"polite\"></output></span> ",
            e(label),
            e(label)
        )
    })
    .collect::<String>();
    format!(
        "<h1 class=\"plain-title\">Administration</h1><p class=\"plain-subtitle\">Manage users, library settings, and background work.</p>\n<section class=\"plain-section\"><h2>Users</h2><div class=\"plain-table-wrap\"><table><thead><tr><th>Username</th><th>Email</th><th>Downloads</th><th>Admin</th><th>Upload</th></tr></thead><tbody>{user_rows}</tbody></table></div><p><a class=\"button\" href=\"/admin/user/new\">Add New User</a></p></section>\n<section class=\"plain-section\"><h2>Configuration</h2><p class=\"plain-links\"><a class=\"button\" href=\"/admin/config\">Basic Configuration</a><a class=\"button\" href=\"/admin/dbconfig\">Database Configuration</a><a class=\"button\" href=\"/admin/viewconfig\">UI Configuration</a><a class=\"button\" href=\"/admin/mailsettings\">Email Settings</a><a class=\"button\" href=\"/admin/scheduledtasks\">Scheduled Tasks</a></p></section>\n<section class=\"plain-section\"><h2>Library jobs</h2><p class=\"plain-links\">{jobs}</p><p><a class=\"button\" href=\"/tasks\">View Tasks</a></p><form method=\"post\" action=\"/admin/rebuild\"><input type=\"hidden\" name=\"csrf_token\" value=\"{csrf}\"><button type=\"submit\">Reseed and Rebuild Frontend</button></form><p></p></section>\n<section class=\"plain-section\"><h2>Administration</h2><p class=\"plain-links\"><a class=\"button\" href=\"/admin/books\">Manage Books</a><a class=\"button\" href=\"/duplicates\">Duplicates</a><a class=\"button\" href=\"/admin/authors\">Authors</a><a class=\"button\" href=\"/admin/clippings\">Clippings</a><a class=\"button\" href=\"/admin/audit_log\">Audit Log</a><a class=\"button\" href=\"/admin/logfile\">Logs</a></p></section>\n<script>document.querySelectorAll('[data-action]').forEach(b=>b.addEventListener('click',async()=>{{b.disabled=true;try{{const r=await fetch(b.dataset.action,{{method:'POST',headers:{{'X-CSRFToken':b.dataset.csrf,'Content-Type':'application/json'}},body:'{{}}'}});if(!r.ok)throw new Error('Request failed ('+r.status+')');}}finally{{b.disabled=false;}}}}));</script>",
        jobs = jobs,
        user_rows = user_rows,
        csrf = e(csrf),
    )
}
