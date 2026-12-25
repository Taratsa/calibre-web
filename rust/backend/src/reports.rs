//! Visitor reports about a book's metadata or licence ("Laporkan").
//!
//! - `POST /api/report` (urlencoded, anonymous): `book` (id), `kind` (`metadata`|`license`), `message`, optional `name`
//!   and `email` (required for a licence report), and the honeypot `website`, which people never see and bots fill. The
//!   public form is Astro's `/lapor/`, which forwards here with the visitor's address for the rate limit. Nothing about
//!   the address is stored.
//!   With the login form's Turnstile keys set, a `cf-turnstile-response` token is required.
//! - `GET /admin/reports?status=&page=` and `POST /admin/reports/<id>/<resolve|dismiss|reopen|delete>`: the
//!   administrator's queue (`ROLE_ADMIN` + CSRF). Only a closed report can be deleted.

use crate::admin::{Admin, csrf_value, require_admin};
use crate::download::escape_html as e;
use crate::twofa::{client_ip, csrf_ok, field, now, page, parse_form, redirect};
use crate::{AppState, auth_page, authdb, library, settings};
use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

const PAGE: &str = "/admin/reports";
const PER_PAGE: i64 = 50;
const MAX_BODY_BYTES: usize = 32 * 1024;
const MESSAGE_CHARS: std::ops::RangeInclusive<usize> = 10..=4000;
const MAX_NAME_CHARS: usize = 100;
const MAX_EMAIL_CHARS: usize = 254;
/// Open reports waiting at once, so a flood from many addresses cannot grow `app.db` without bound.
const MAX_OPEN: i64 = 1000;
/// Accepted reports per address: a short burst window and a daily one.
const LIMITS: [(&str, usize, Duration); 2] = [
    ("report", 5, Duration::from_secs(600)),
    ("report-day", 20, Duration::from_secs(86_400)),
];
const STATUSES: [&str; 3] = ["open", "resolved", "dismissed"];
const FORBIDDEN: (&str, &str) = (
    "Only administrators can review reports.",
    "Hanya administrator yang dapat meninjau laporan.",
);

const DDL: &str = "CREATE TABLE IF NOT EXISTS book_report (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    book_id INTEGER NOT NULL,
    book_title TEXT NOT NULL,
    kind TEXT NOT NULL,
    message TEXT NOT NULL,
    name TEXT NOT NULL DEFAULT '',
    email TEXT NOT NULL DEFAULT '',
    status TEXT NOT NULL DEFAULT 'open',
    created_at TEXT NOT NULL,
    decided_by INTEGER,
    decided_at TEXT
);
CREATE INDEX IF NOT EXISTS ix_book_report_status ON book_report (status, id);";

pub fn ensure_schema(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(DDL)
}

pub fn open_count(app_db: &std::path::Path) -> rusqlite::Result<i64> {
    settings::open_read_only(app_db)?.query_row(
        "SELECT count(*) FROM book_report WHERE status = 'open'",
        [],
        |row| row.get(0),
    )
}

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route(
            "/api/report",
            post(submit).layer(DefaultBodyLimit::max(MAX_BODY_BYTES)),
        )
        .route(PAGE, get(list))
        .route("/admin/reports/{id}/{action}", post(decide))
}

fn answer(status: StatusCode, body: serde_json::Value) -> Response {
    let mut response = (status, axum::Json(body)).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn refuse(status: StatusCode, code: &str) -> Response {
    answer(status, serde_json::json!({ "error": code }))
}

struct Report {
    book_id: i64,
    kind: &'static str,
    message: String,
    name: String,
    email: String,
}

/// The validated report, or the machine code the form page turns into a message.
fn validate(form: &[(String, String)]) -> Result<Report, &'static str> {
    let text = |name: &str| {
        field(form, name)
            .unwrap_or("")
            .replace("\r\n", "\n")
            .replace('\0', "")
            .trim()
            .to_owned()
    };
    let book_id = text("book")
        .parse::<i64>()
        .ok()
        .filter(|id| *id > 0)
        .ok_or("book")?;
    let kind = match text("kind").as_str() {
        "metadata" => "metadata",
        "license" => "license",
        _ => return Err("kind"),
    };
    let message = text("message");
    if !MESSAGE_CHARS.contains(&message.chars().count()) {
        return Err("message");
    }
    let name = text("name");
    if name.chars().count() > MAX_NAME_CHARS || name.chars().any(char::is_control) {
        return Err("name");
    }
    let email = text("email");
    let plausible = email.chars().count() <= MAX_EMAIL_CHARS
        && !email.chars().any(|c| c.is_whitespace() || c.is_control())
        && email
            .split_once('@')
            .is_some_and(|(local, domain)| !local.is_empty() && domain.contains('.'));
    // A licence claim needs a way to answer it.
    if (!email.is_empty() && !plausible) || (email.is_empty() && kind == "license") {
        return Err("email");
    }
    Ok(Report {
        book_id,
        kind,
        message,
        name,
        email,
    })
}

async fn submit(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Bytes) -> Response {
    let form = parse_form(&String::from_utf8_lossy(&body));
    // Answer a bot as if it had succeeded, so it learns nothing.
    if field(&form, "website").is_some_and(|value| !value.is_empty()) {
        return answer(StatusCode::CREATED, serde_json::json!({ "ok": true }));
    }
    let report = match validate(&form) {
        Ok(report) => report,
        Err(code) => return refuse(StatusCode::BAD_REQUEST, code),
    };
    let Ok(current) = state.settings().await else {
        return refuse(StatusCode::SERVICE_UNAVAILABLE, "unavailable");
    };
    if !current.anonymous_browse {
        return refuse(StatusCode::NOT_FOUND, "book");
    }
    // The proxy always names the client; callers without it share one bucket.
    let ip = client_ip(&headers);
    for (bucket, limit, window) in LIMITS {
        if !state.limits.allow(&format!("{bucket}:{ip}"), limit, window) {
            return refuse(StatusCode::TOO_MANY_REQUESTS, "rate");
        }
    }
    // As on the login form: half a configuration must not silently drop the check.
    if state.turnstile.is_none() && crate::turnstile::Turnstile::misconfigured() {
        return refuse(StatusCode::SERVICE_UNAVAILABLE, "unavailable");
    }
    if let Some(turnstile) = state.turnstile.as_ref() {
        let token = field(&form, "cf-turnstile-response").unwrap_or("");
        if !turnstile.verify(&state.http_client, token, &ip).await {
            return refuse(StatusCode::BAD_REQUEST, "captcha");
        }
    }
    let (app_db, metadata) = (state.app_db.clone(), current.metadata_db());
    let stored = tokio::task::spawn_blocking(move || -> rusqlite::Result<Response> {
        let guest = settings::load_guest_access(&app_db)?;
        if !library::book_visible(
            &metadata,
            report.book_id,
            &guest.language,
            &guest.denied,
            &guest.allowed,
        )? {
            return Ok(refuse(StatusCode::NOT_FOUND, "book"));
        }
        let title: Option<String> = settings::open_read_only(&metadata)?
            .query_row(
                "SELECT title FROM books WHERE id = ?1",
                [report.book_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(title) = title else {
            return Ok(refuse(StatusCode::NOT_FOUND, "book"));
        };
        let conn = authdb::open(&app_db)?;
        // One statement, so concurrent submissions cannot pass the cap together.
        let inserted = conn.execute(
            "INSERT INTO book_report (book_id, book_title, kind, message, name, email, created_at)
             SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7
             WHERE (SELECT count(*) FROM book_report WHERE status = 'open') < ?8",
            params![
                report.book_id,
                title,
                report.kind,
                report.message,
                report.name,
                report.email,
                stamp(),
                MAX_OPEN
            ],
        )?;
        Ok(if inserted == 1 {
            answer(StatusCode::CREATED, serde_json::json!({ "ok": true }))
        } else {
            refuse(StatusCode::SERVICE_UNAVAILABLE, "full")
        })
    })
    .await;
    match stored {
        Ok(Ok(response)) => response,
        failure => {
            tracing::warn!(?failure, "cannot store a book report");
            refuse(StatusCode::SERVICE_UNAVAILABLE, "unavailable")
        }
    }
}

fn stamp() -> String {
    chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

struct Row {
    id: i64,
    book_id: i64,
    book_title: String,
    kind: String,
    message: String,
    name: String,
    email: String,
    created_at: String,
}

fn read_page(
    app_db: &std::path::Path,
    status: &str,
    wanted: i64,
) -> rusqlite::Result<(Vec<Row>, i64, i64, i64)> {
    let conn = settings::open_read_only(app_db)?;
    let total: i64 = conn.query_row(
        "SELECT count(*) FROM book_report WHERE status = ?1",
        [status],
        |row| row.get(0),
    )?;
    let pages = ((total + PER_PAGE - 1) / PER_PAGE).max(1);
    let current = wanted.clamp(1, pages);
    let mut statement = conn.prepare(
        "SELECT id, book_id, book_title, kind, message, name, email, created_at
         FROM book_report WHERE status = ?1 ORDER BY id DESC LIMIT ?2 OFFSET ?3",
    )?;
    let rows = statement
        .query_map(params![status, PER_PAGE, (current - 1) * PER_PAGE], |row| {
            Ok(Row {
                id: row.get(0)?,
                book_id: row.get(1)?,
                book_title: row.get(2)?,
                kind: row.get(3)?,
                message: row.get(4)?,
                name: row.get(5)?,
                email: row.get(6)?,
                created_at: row.get(7)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok((rows, total, current, pages))
}

async fn list(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let admin = match require_admin(&state, &headers, PAGE, FORBIDDEN).await {
        Ok(admin) => admin,
        Err(response) => return *response,
    };
    let status = STATUSES
        .into_iter()
        .find(|status| query.get("status").is_some_and(|value| value == status))
        .unwrap_or("open");
    let wanted = query.get("page").and_then(|v| v.parse().ok()).unwrap_or(1);
    let app_db = state.app_db.clone();
    let read = tokio::task::spawn_blocking(move || read_page(&app_db, status, wanted)).await;
    let Ok(Ok((rows, total, current, pages))) = read else {
        return crate::plain::internal_error();
    };
    let body = render(
        &admin,
        &csrf_value(&admin, &headers),
        status,
        &rows,
        (total, current, pages),
        query.get("error").map(String::as_str),
    );
    let title = if admin.locale.starts_with("en") {
        "Book reports"
    } else {
        "Laporan buku"
    };
    page(
        auth_page::layout(
            &admin.settings.title,
            admin.locale,
            title,
            &body,
            None,
            Some(&admin.name),
        ),
        StatusCode::OK,
    )
}

fn render(
    admin: &Admin,
    csrf: &str,
    status: &str,
    rows: &[Row],
    (total, current, pages): (i64, i64, i64),
    error: Option<&str>,
) -> String {
    use std::fmt::Write;
    let english = admin.locale.starts_with("en");
    let t = |en: &'static str, id: &'static str| if english { en } else { id };
    let mut out = String::new();
    let _ = write!(
        out,
        "<h1 class=\"plain-title\">{}</h1>\n<nav class=\"agent-pager\">",
        t("Book reports", "Laporan buku")
    );
    for (value, label) in [
        ("open", t("Open", "Terbuka")),
        ("resolved", t("Resolved", "Selesai")),
        ("dismissed", t("Dismissed", "Diabaikan")),
    ] {
        if value == status {
            let _ = write!(
                out,
                "<span class=\"agent-page-current\" aria-current=\"page\">{label} ({total})</span>"
            );
        } else {
            let _ = write!(out, "<a href=\"{PAGE}?status={value}\">{label}</a>");
        }
    }
    out.push_str("</nav>\n");
    if let Some(error) = error {
        let message = if error == "csrf" {
            t(
                "The form expired. Try again.",
                "Formulir kedaluwarsa. Coba lagi.",
            )
        } else {
            t(
                "That report could not be changed.",
                "Laporan itu tidak dapat diubah.",
            )
        };
        let _ = writeln!(
            out,
            "<p class=\"flash flash-error\" role=\"alert\">{message}</p>"
        );
    }
    if rows.is_empty() {
        let _ = writeln!(
            out,
            "<p class=\"plain-muted\">{}</p>",
            t("No reports.", "Tidak ada laporan.")
        );
        return out;
    }
    out.push_str("<ol class=\"agent-list\">\n");
    for row in rows {
        let kind = if row.kind == "license" {
            t("Licence / copyright", "Lisensi / hak cipta")
        } else {
            t("Metadata", "Metadata")
        };
        let _ = write!(
            out,
            "<li class=\"agent-item\">\n<p class=\"agent-title\"><span class=\"plain-badge\">#{id}</span> \
             <span class=\"plain-badge\">{kind}</span> <a href=\"/book/{book}/\">#{book} {title}</a></p>\n\
             <p class=\"agent-meta plain-muted\">{created} UTC",
            id = row.id,
            book = row.book_id,
            title = e(&row.book_title),
            created = e(&row.created_at),
        );
        if !row.name.is_empty() {
            let _ = write!(out, " · {}", e(&row.name));
        }
        if !row.email.is_empty() {
            let _ = write!(out, " · <a href=\"mailto:{0}\">{0}</a>", e(&row.email));
        }
        let _ = write!(
            out,
            "</p>\n<p class=\"report-message\">{}</p>\n<div class=\"agent-item-actions\">\
             <a href=\"/admin/book/{}\">{}</a>",
            e(&row.message),
            row.book_id,
            t("Edit book", "Sunting buku")
        );
        let actions: &[(&str, &str)] = if status == "open" {
            &[
                ("resolve", t("Mark resolved", "Tandai selesai")),
                ("dismiss", t("Dismiss", "Abaikan")),
            ]
        } else {
            &[
                ("reopen", t("Reopen", "Buka lagi")),
                ("delete", t("Delete permanently", "Hapus permanen")),
            ]
        };
        for (action, label) in actions {
            let _ = write!(
                out,
                "<form method=\"post\" action=\"{PAGE}/{id}/{action}\">\
                 <input type=\"hidden\" name=\"csrf_token\" value=\"{csrf}\">\
                 <input type=\"hidden\" name=\"status\" value=\"{status}\">\
                 <button type=\"submit\">{label}</button></form>",
                id = row.id,
                csrf = e(csrf),
            );
        }
        out.push_str("</div>\n</li>\n");
    }
    out.push_str("</ol>\n");
    if pages > 1 {
        out.push_str("<nav class=\"agent-pager\">");
        if current > 1 {
            let _ = write!(
                out,
                "<a href=\"{PAGE}?status={status}&amp;page={}\" rel=\"prev\">{}</a>",
                current - 1,
                t("Previous", "Sebelumnya")
            );
        }
        let _ = write!(out, "<span>{current} / {pages}</span>");
        if current < pages {
            let _ = write!(
                out,
                "<a href=\"{PAGE}?status={status}&amp;page={}\" rel=\"next\">{}</a>",
                current + 1,
                t("Next", "Berikutnya")
            );
        }
        out.push_str("</nav>\n");
    }
    out
}

async fn decide(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((id, action)): Path<(i64, String)>,
    body: Bytes,
) -> Response {
    let admin = match require_admin(&state, &headers, PAGE, FORBIDDEN).await {
        Ok(admin) => admin,
        Err(response) => return *response,
    };
    let form = parse_form(&String::from_utf8_lossy(&body));
    let back = STATUSES
        .into_iter()
        .find(|status| field(&form, "status") == Some(*status))
        .unwrap_or("open");
    if !csrf_ok(&state, &headers, &form, &admin.secret, now()).await {
        return redirect(&format!("{PAGE}?status={back}&error=csrf"), None);
    }
    let sql = match action.as_str() {
        "resolve" => {
            "UPDATE book_report SET status = 'resolved', decided_by = ?2, decided_at = ?3 WHERE id = ?1 AND status = 'open'"
        }
        "dismiss" => {
            "UPDATE book_report SET status = 'dismissed', decided_by = ?2, decided_at = ?3 WHERE id = ?1 AND status = 'open'"
        }
        "reopen" => {
            "UPDATE book_report SET status = 'open', decided_by = ?2, decided_at = ?3 WHERE id = ?1 AND status != 'open'"
        }
        "delete" => {
            "DELETE FROM book_report WHERE id = ?1 AND status != 'open' AND ?2 IS NOT NULL AND ?3 IS NOT NULL"
        }
        _ => return crate::plain::not_found(),
    };
    let (app_db, admin_id, ip) = (state.app_db.clone(), admin.id, client_ip(&headers));
    let changed = tokio::task::spawn_blocking(move || -> rusqlite::Result<bool> {
        let changed = authdb::open(&app_db)?.execute(sql, params![id, admin_id, stamp()])?;
        if changed == 1 {
            authdb::audit_resource(
                &app_db,
                admin_id,
                &format!("report_{action}"),
                "book_report",
                Some(&id.to_string()),
                "",
                &ip,
            );
        }
        Ok(changed == 1)
    })
    .await;
    match changed {
        Ok(Ok(true)) => redirect(&format!("{PAGE}?status={back}"), None),
        _ => redirect(&format!("{PAGE}?status={back}&error=conflict"), None),
    }
}
