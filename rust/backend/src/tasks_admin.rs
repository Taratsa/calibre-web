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

fn runtime(
    started: Option<DateTime<Utc>>,
    ended: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> String {
    let Some(started) = started else {
        return String::new();
    };
    let seconds = (ended.unwrap_or(now) - started).num_seconds().max(0);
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

/// Seconds still to go from elapsed time and the fraction done; `None` until the task is running with a
/// measurable fraction (and while paused, so the estimate is not frozen).
fn eta_seconds(task: &TaskView, now: DateTime<Utc>) -> Option<u64> {
    if task.stat != Stat::Started || task.paused || task.pause_requested {
        return None;
    }
    if !(task.progress > 0.0 && task.progress < 1.0) || !task.progress.is_finite() {
        return None;
    }
    let elapsed_ms = (now - task.started?).num_milliseconds();
    if elapsed_ms <= 0 {
        return None;
    }
    let remaining_ms = elapsed_ms as f64 * (1.0 - task.progress) / task.progress;
    if !remaining_ms.is_finite() {
        return None;
    }
    Some((remaining_ms / 1000.0).ceil().clamp(1.0, u64::MAX as f64) as u64)
}

/// Compact remaining-time text for the ETA column, in the page's language.
fn format_eta(locale: &str, seconds: u64) -> String {
    let en = locale.starts_with("en");
    if seconds < 60 {
        return if en {
            "~<1m".to_owned()
        } else {
            "~<1mnt".to_owned()
        };
    }
    let minutes = seconds.div_ceil(60);
    if minutes < 60 {
        return if en {
            format!("~{minutes}m")
        } else {
            format!("~{minutes}mnt")
        };
    }
    let hours = minutes / 60;
    let rem_minutes = minutes % 60;
    if hours < 24 {
        if rem_minutes == 0 {
            if en {
                format!("~{hours}h")
            } else {
                format!("~{hours}j")
            }
        } else if en {
            format!("~{hours}h {rem_minutes:02}m")
        } else {
            format!("~{hours}j {rem_minutes:02}mnt")
        }
    } else {
        let days = hours / 24;
        let rem_hours = hours % 24;
        if rem_hours == 0 {
            if en {
                format!("~{days}d")
            } else {
                format!("~{days}hr")
            }
        } else if en {
            format!("~{days}d {rem_hours}h")
        } else {
            format!("~{days}hr {rem_hours}j")
        }
    }
}

fn eta_text(locale: &str, task: &TaskView, now: DateTime<Utc>) -> String {
    eta_seconds(task, now).map_or_else(|| "–".to_owned(), |seconds| format_eta(locale, seconds))
}

fn rows_html(
    locale: &str,
    access: &crate::settings::Access,
    user: &str,
    csrf: &str,
    tasks: &[TaskView],
    now: DateTime<Utc>,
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
            "<td>{}</td><td>{}</td><td>{} %</td><td class=\"plain-muted\">{}</td><td>{}</td><td>{}</td><td>{}</td>",
            e(&message),
            e(status_text(locale, task)),
            (task.progress * 100.0).round() as i64,
            e(&eta_text(locale, task, now)),
            e(&runtime(task.started, task.ended, now)),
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
            if admin { 9 } else { 7 },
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
         <div class=\"plain-table-wrap\"><table id=\"tasktable\"><thead><tr>{headers}<th>{task}</th><th>{status}</th><th>{progress}</th><th>{eta}</th><th>{runtime}</th><th>{start}</th><th>{message}</th>{actions}</tr></thead>{rows}</table></div>\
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
        eta = "ETA",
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
    let rows = rows_html(&access.locale, &access, &user, &csrf, &tasks, Utc::now());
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
            Utc::now(),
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

#[cfg(test)]
mod tests {
    use super::*;

    fn view(stat: Stat, progress: f64, started: Option<DateTime<Utc>>) -> TaskView {
        TaskView {
            num: 1,
            user: "admin".to_owned(),
            name: "OCR scan".to_owned(),
            message: String::new(),
            stat,
            progress,
            error: None,
            added: Utc::now(),
            started,
            ended: None,
            hidden: false,
            cancellable: true,
            pausable: false,
            paused: false,
            pause_requested: false,
            scheduled: false,
        }
    }

    fn at(text: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(text)
            .unwrap()
            .with_timezone(&Utc)
    }

    #[test]
    fn eta_uses_elapsed_time_and_progress() {
        let now = at("2026-12-24T08:00:00Z");
        let task = view(
            Stat::Started,
            0.25,
            Some(now - chrono::Duration::seconds(100)),
        );
        assert_eq!(eta_seconds(&task, now), Some(300));
        let task = view(
            Stat::Started,
            0.5,
            Some(now - chrono::Duration::seconds(90)),
        );
        assert_eq!(eta_seconds(&task, now), Some(90));
    }

    #[test]
    fn eta_is_only_shown_while_measurably_running() {
        let now = at("2026-12-24T08:00:00Z");
        let started = Some(now - chrono::Duration::seconds(100));
        assert_eq!(eta_seconds(&view(Stat::Waiting, 0.5, started), now), None);
        assert_eq!(eta_seconds(&view(Stat::Success, 0.5, started), now), None);
        assert_eq!(eta_seconds(&view(Stat::Started, 0.0, started), now), None);
        assert_eq!(eta_seconds(&view(Stat::Started, 1.0, started), now), None);
        assert_eq!(eta_seconds(&view(Stat::Started, 0.5, None), now), None);
        let mut paused = view(Stat::Started, 0.5, started);
        paused.paused = true;
        assert_eq!(eta_seconds(&paused, now), None);
        let mut pausing = view(Stat::Started, 0.5, started);
        pausing.pause_requested = true;
        assert_eq!(eta_seconds(&pausing, now), None);
    }

    #[test]
    fn eta_text_is_compact_and_localised() {
        assert_eq!(format_eta("en", 45), "~<1m");
        assert_eq!(format_eta("id", 45), "~<1mnt");
        assert_eq!(format_eta("en", 60), "~1m");
        assert_eq!(format_eta("en", 125), "~3m");
        assert_eq!(format_eta("en", 4500), "~1h 15m");
        assert_eq!(format_eta("id", 4500), "~1j 15mnt");
        assert_eq!(format_eta("en", 7200), "~2h");
        assert_eq!(format_eta("id", 7200), "~2j");
        assert_eq!(format_eta("en", 90_000), "~1d 1h");
        assert_eq!(format_eta("id", 90_000), "~1hr 1j");
        assert_eq!(format_eta("id", 86_400), "~1hr");
    }

    #[test]
    fn the_task_row_has_an_eta_column() {
        let now = at("2026-12-24T08:00:00Z");
        let access = crate::settings::Access {
            id: 1,
            language: "all".to_owned(),
            role: ROLE_ADMIN,
            denied: String::new(),
            allowed: String::new(),
            sidebar_view: 0,
            locale: "en".to_owned(),
            has_archived: false,
        };
        let task = view(
            Stat::Started,
            0.25,
            Some(now - chrono::Duration::seconds(100)),
        );
        let rows = rows_html("en", &access, "admin", "csrf", &[task], now);
        assert!(
            rows.contains("<td>25 %</td><td class=\"plain-muted\">~5m</td>"),
            "{rows}"
        );
        let finished = view(
            Stat::Success,
            1.0,
            Some(now - chrono::Duration::seconds(100)),
        );
        let rows = rows_html("en", &access, "admin", "csrf", &[finished], now);
        assert!(
            rows.contains("<td>100 %</td><td class=\"plain-muted\">–</td>"),
            "{rows}"
        );
    }
}
