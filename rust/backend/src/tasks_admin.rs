//! `/tasks`, `/tasks/rows` and the admin cancel button for the Rust job queue.
//!
//! Port of `cps/tasks_status.py`: non-admins see only tasks whose `user` is their account; administrators see all.
//! The first page is full HTML and the rows endpoint is the htmx fragment. The page polls every five seconds, matching
//! `plain_tasks.html`; no task is started by viewing it.

use crate::admin::{ROLE_ADMIN, require_admin};
use crate::download::escape_html as e;
use crate::jobs::{Stat, TaskView};
use crate::twofa::{csrf_ok, now, parse_form, redirect};
use crate::{AppState, auth_page};
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use chrono::{DateTime, Utc};
use std::sync::Arc;

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/tasks", get(page))
        .route("/tasks/rows", get(rows))
        .route("/tasks/{id}/cancel", post(cancel))
        .route("/tasks/{id}/pause", post(pause))
        .route("/tasks/{id}/resume", post(resume))
}

const FORBIDDEN: (&str, &str) = (
    "Only administrators can cancel tasks.",
    "Hanya administrator yang dapat membatalkan tugas.",
);

fn t(locale: &str, en: &'static str, id: &'static str) -> &'static str {
    if locale.starts_with("en") { en } else { id }
}

fn html(body: String, status: StatusCode) -> Response {
    let mut response = (status, body).into_response();
    response.headers_mut().insert(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("text/html; charset=utf-8"),
    );
    response.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("private, no-store"),
    );
    response
}

struct Identity {
    access: crate::settings::Access,
    settings: crate::settings::Settings,
    name: String,
    csrf: String,
}

#[allow(clippy::result_large_err)]
async fn identity(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    next: &str,
) -> Result<Identity, Response> {
    let settings = state
        .settings()
        .await
        .map_err(|_| redirect(&format!("/login?next={}", urlencoding(next)), None))?;
    let access = match crate::session::identify(state, &settings, headers).await {
        Ok(crate::session::Who::User(access)) => access,
        _ => {
            return Err(redirect(
                &format!("/login?next={}", urlencoding(next)),
                None,
            ));
        }
    };
    let name = crate::authdb::user_name(&state.app_db, access.id)
        .map_err(|_| redirect(&format!("/login?next={}", urlencoding(next)), None))?
        .ok_or_else(|| redirect(&format!("/login?next={}", urlencoding(next)), None))?;
    let csrf = crate::session::session_csrf(headers, &state.secret(&settings), now())
        .ok()
        .flatten()
        .map(|value| crate::session::csrf_token(&state.secret(&settings), &value, now()))
        .unwrap_or_default();
    Ok(Identity {
        access,
        settings: (*settings).clone(),
        name,
        csrf,
    })
}

fn urlencoding(value: &str) -> String {
    form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

fn status_text(locale: &str, task: &TaskView) -> &'static str {
    if task.paused {
        return t(locale, "Paused", "Dijeda");
    }
    if task.pause_requested {
        return t(locale, "Pausing…", "Menjeda…");
    }
    match task.stat {
        Stat::Waiting => t(locale, "Waiting", "Menunggu"),
        Stat::Fail => t(locale, "Failed", "Gagal"),
        Stat::Started => t(locale, "Started", "Dimulai"),
        Stat::Success => t(locale, "Finished", "Selesai"),
        Stat::Ended => t(locale, "Ended", "Berakhir"),
        Stat::Cancelled => t(locale, "Cancelled", "Dibatalkan"),
    }
}

fn action_form(task: u64, action: &str, csrf: &str, label: &str) -> String {
    format!(
        "<form method=\"post\" action=\"/tasks/{task}/{action}\" style=\"display:inline\"><input type=\"hidden\" name=\"csrf_token\" value=\"{}\"><button type=\"submit\">{}</button></form> ",
        e(csrf),
        e(label),
    )
}

fn runtime(started: Option<DateTime<Utc>>, ended: Option<DateTime<Utc>>) -> String {
    let Some(started) = started else {
        return String::new();
    };
    let seconds = (ended.unwrap_or_else(Utc::now) - started)
        .num_seconds()
        .max(0);
    let hours = seconds / 3600;
    let minutes = (seconds % 3600) / 60;
    let seconds = seconds % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}s")
    } else if minutes > 0 {
        format!("{minutes}:{seconds:02}s")
    } else {
        format!("{seconds:2}s")
    }
}

fn rows_html(
    locale: &str,
    access: &crate::settings::Access,
    user: &str,
    csrf: &str,
    tasks: &[TaskView],
) -> String {
    let admin = access.role & ROLE_ADMIN != 0;
    let mut body = String::from("<tbody id=\"taskrows\">");
    let mut tasks: Vec<&TaskView> = tasks
        .iter()
        .filter(|task| admin || task.user == user)
        .collect();
    tasks.sort_by_key(|task| std::cmp::Reverse(task.num));
    for task in &tasks {
        let message = if task.message.is_empty() {
            task.name.clone()
        } else {
            format!("{}: {}", task.name, task.message)
        };
        let error = task.error.as_deref().unwrap_or("");
        body.push_str("<tr>");
        if admin {
            body.push_str(&format!("<td>{}</td>", e(&task.user)));
        }
        body.push_str(&format!(
            "<td>{}</td><td>{}</td><td>{} %</td><td>{}</td><td>{}</td><td>{}</td>",
            e(&message),
            e(status_text(locale, task)),
            (task.progress * 100.0).round() as i64,
            e(&runtime(task.started, task.ended)),
            e(&task.started.map_or_else(String::new, |at| at.to_rfc3339())),
            e(error),
        ));
        if admin {
            let mut actions = String::new();
            if !task.stat.dead() {
                if task.paused {
                    actions.push_str(&action_form(
                        task.num,
                        "resume",
                        csrf,
                        t(locale, "Resume", "Lanjutkan"),
                    ));
                } else if task.pausable && !task.pause_requested {
                    actions.push_str(&action_form(
                        task.num,
                        "pause",
                        csrf,
                        t(locale, "Pause", "Jeda"),
                    ));
                }
                if task.cancellable {
                    actions.push_str(&action_form(
                        task.num,
                        "cancel",
                        csrf,
                        t(locale, "Cancel", "Batal"),
                    ));
                }
            }
            body.push_str(&format!("<td>{actions}</td>"));
        }
        body.push_str("</tr>\n");
    }
    if tasks.is_empty() {
        body.push_str(&format!(
            "<tr><td colspan=\"{}\">{}</td></tr>",
            if admin { 8 } else { 6 },
            e(t(
                locale,
                "No active or recent tasks.",
                "Tidak ada tugas aktif atau terbaru."
            )),
        ));
    }
    body.push_str("</tbody>");
    body
}

fn page_html(
    locale: &str,
    body_rows: &str,
    admin: bool,
    title: &str,
    user: &str,
    csrf: &str,
) -> String {
    let headers = if admin {
        format!("<th>{}</th>", e(t(locale, "User", "Pengguna")))
    } else {
        String::new()
    };
    let body = format!(
        "<h1 class=\"plain-title\">{tasks}</h1><p class=\"plain-subtitle\">{subtitle}</p>\
         <div class=\"plain-table-wrap\"><table id=\"tasktable\"><thead><tr>{headers}<th>{task}</th><th>{status}</th><th>{progress}</th><th>{runtime}</th><th>{start}</th><th>{message}</th>{actions}</tr></thead>{rows}</table></div>\
         <p id=\"task-status\" class=\"plain-muted\" role=\"status\" aria-live=\"polite\"></p>\
         <script>setInterval(() => fetch('/tasks/rows').then(r => r.text()).then(html => {{ const old=document.getElementById('taskrows'); const parsed=new DOMParser().parseFromString(html,'text/html').querySelector('tbody'); if(parsed) old.replaceWith(parsed); }}), 5000);</script>",
        tasks = e(t(locale, "Tasks", "Tugas")),
        subtitle = e(t(
            locale,
            "Background work running on the server.",
            "Pekerjaan latar belakang yang berjalan di server."
        )),
        headers = headers,
        task = e(t(locale, "Task", "Tugas")),
        status = e(t(locale, "Status", "Status")),
        progress = e(t(locale, "Progress", "Kemajuan")),
        runtime = e(t(locale, "Run Time", "Waktu Jalan")),
        start = e(t(locale, "Start Time", "Waktu Mulai")),
        message = e(t(locale, "Message", "Pesan")),
        actions = if admin {
            format!("<th>{}</th>", e(t(locale, "Actions", "Aksi")))
        } else {
            String::new()
        },
        rows = body_rows,
    );
    auth_page::layout_htmx(
        title,
        locale,
        t(locale, "Tasks", "Tugas"),
        &body,
        user,
        csrf,
        admin,
    )
}

async fn page(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let identity = match identity(&state, &headers, "/tasks").await {
        Ok(identity) => identity,
        Err(response) => return response,
    };
    let Identity {
        access,
        settings,
        name: user,
        csrf,
    } = identity;
    let tasks = state.queue().tasks();
    let rows = rows_html(&access.locale, &access, &user, &csrf, &tasks);
    html(
        page_html(
            &access.locale,
            &rows,
            access.role & ROLE_ADMIN != 0,
            &settings.title,
            &user,
            &csrf,
        ),
        StatusCode::OK,
    )
}

async fn rows(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let identity = match identity(&state, &headers, "/tasks").await {
        Ok(identity) => identity,
        Err(response) => return response,
    };
    let Identity {
        access,
        name: user,
        csrf,
        ..
    } = identity;
    html(
        rows_html(
            &access.locale,
            &access,
            &user,
            &csrf,
            &state.queue().tasks(),
        ),
        StatusCode::OK,
    )
}

async fn cancel(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<u64>,
    body: Bytes,
) -> Response {
    let admin = match require_admin(&state, &headers, "/tasks", FORBIDDEN).await {
        Ok(admin) => admin,
        Err(response) => return *response,
    };
    let form = parse_form(&String::from_utf8_lossy(&body));
    if !csrf_ok(&state, &headers, &form, &admin.secret, now()).await {
        return redirect("/tasks?error=csrf", None);
    }
    state.queue().cancel(id);
    rows(State(state), headers).await
}

async fn pause(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<u64>,
    body: Bytes,
) -> Response {
    control(state, headers, id, body, |queue, id| queue.pause(id)).await
}

async fn resume(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<u64>,
    body: Bytes,
) -> Response {
    control(state, headers, id, body, |queue, id| queue.resume(id)).await
}

/// Admin + CSRF gate shared by pause and resume; a stale or invalid request changes nothing and returns the rows.
async fn control(
    state: Arc<AppState>,
    headers: HeaderMap,
    id: u64,
    body: Bytes,
    act: impl FnOnce(&crate::jobs::Queue, u64) -> bool,
) -> Response {
    let admin = match require_admin(&state, &headers, "/tasks", FORBIDDEN).await {
        Ok(admin) => admin,
        Err(response) => return *response,
    };
    let form = parse_form(&String::from_utf8_lossy(&body));
    if !csrf_ok(&state, &headers, &form, &admin.secret, now()).await {
        return redirect("/tasks?error=csrf", None);
    }
    act(state.queue(), id);
    rows(State(state), headers).await
}
