//! `/admin/fixity`: coverage and problems of the checksum records, a button that queues the verification pass, a
//! "keep the file as it is now" action for a reviewed `changed` row, and the `sha256sum`-format manifest.

use crate::AppState;
use crate::admin::{csrf_value, require_admin};
use crate::auth_page;
use crate::download::escape_html as e;
use crate::fixity;
use crate::fixity_job::{FixityVerify, Mode};
use crate::twofa::{csrf_ok, now, parse_form, redirect};
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use rusqlite::OpenFlags;
use std::collections::HashMap;
use std::sync::Arc;

const FORBIDDEN: (&str, &str) = (
    "Only administrators can manage checksums.",
    "Hanya administrator yang dapat mengelola checksum.",
);
const JOB_NAME: &str = "Checksum Verification";
/// Problem rows shown on the page; the rest are in the counts.
const SHOWN: usize = 200;

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/admin/fixity", get(page))
        .route("/admin/fixity/run", post(run))
        .route("/admin/fixity/accept", post(accept))
        .route("/admin/fixity/manifest.sha256", get(manifest))
}

fn encode(value: &str) -> String {
    form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

struct Problem {
    book: i64,
    format: String,
    rel_path: String,
    status: String,
    kind: String,
    recorded: String,
    observed: Option<String>,
    verified_at: String,
}

struct View {
    data_rows: i64,
    baselines: i64,
    by_status: Vec<(String, i64)>,
    by_kind: Vec<(String, i64)>,
    oldest: Option<String>,
    confirmed: usize,
    problems: Vec<Problem>,
}

fn load_view(state: &AppState, metadata_db: &std::path::Path) -> Result<View, String> {
    let conn = fixity::open(&state.app_db).map_err(|error| error.to_string())?;
    let count = |sql: &str| -> rusqlite::Result<Vec<(String, i64)>> {
        let mut statement = conn.prepare(sql)?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect()
    };
    let by_status =
        count("SELECT status, count(*) FROM fixity_file GROUP BY status ORDER BY 2 DESC")
            .map_err(|error| error.to_string())?;
    let by_kind = count("SELECT kind, count(*) FROM fixity_file GROUP BY kind ORDER BY 2 DESC")
        .map_err(|error| error.to_string())?;
    let baselines = by_status.iter().map(|(_, n)| n).sum();
    let oldest = conn
        .query_row("SELECT min(verified_at) FROM fixity_file", [], |row| {
            row.get(0)
        })
        .map_err(|error| error.to_string())?;
    let mut statement = conn
        .prepare(
            "SELECT book_id, format, rel_path, status, kind, sha256, observed_sha256, verified_at
             FROM fixity_file WHERE status <> 'ok' OR kind <> 'ok'
             ORDER BY CASE status WHEN 'corrupt' THEN 0 WHEN 'missing' THEN 1 WHEN 'changed' THEN 2 ELSE 3 END, book_id
             LIMIT ?1",
        )
        .map_err(|error| error.to_string())?;
    let problems = statement
        .query_map([SHOWN as i64], |row| {
            Ok(Problem {
                book: row.get(0)?,
                format: row.get(1)?,
                rel_path: row.get(2)?,
                status: row.get(3)?,
                kind: row.get(4)?,
                recorded: row.get(5)?,
                observed: row.get(6)?,
                verified_at: row.get(7)?,
            })
        })
        .map_err(|error| error.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.to_string())?;
    let data_rows = rusqlite::Connection::open_with_flags(
        metadata_db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .and_then(|conn| conn.query_row("SELECT count(*) FROM data", [], |row| row.get(0)))
    .map_err(|error| error.to_string())?;
    let confirmed = fixity::confirmed_hashes(&fixity::confirmed_path(&state.app_db)).len();
    Ok(View {
        data_rows,
        baselines,
        by_status,
        by_kind,
        oldest,
        confirmed,
        problems,
    })
}

fn render(view: &View, csrf: &str, running: bool, query: &HashMap<String, String>) -> String {
    let mut out = String::from(
        "<section class=\"plain-section\"><h1 class=\"plain-title\">Checksums (fixity)</h1>",
    );
    out.push_str(
        "<p>A SHA-256 is recorded for every stored book file and re-read on demand. <b>corrupt</b> = same size and \
         modification time but different bytes (the file system did not write it). <b>changed</b> = something rewrote \
         the file. <b>missing</b> = the catalogue lists a file that is not on disk. Structural kinds: \
         <b>wrong-type</b> (bytes do not match the extension), <b>truncated</b> (PDF without <code>%%EOF</code>), \
         <b>bad-zip</b> (EPUB that does not open), <b>empty</b>.</p>",
    );
    if query.contains_key("queued") {
        out.push_str("<p role=\"status\">Verification queued. Watch the Tasks page.</p>");
    }
    if query.contains_key("accepted") {
        out.push_str("<p role=\"status\">The file as it is now is the new baseline.</p>");
    }
    if query.contains_key("csrf") {
        out.push_str(
            "<p role=\"alert\" class=\"alert flash-error\">The form expired. Try again.</p>",
        );
    }
    if let Some(error) = query.get("error") {
        out.push_str(&format!(
            "<p role=\"alert\" class=\"alert flash-error\">{}</p>",
            e(error)
        ));
    }
    if running {
        out.push_str("<p role=\"status\">A verification pass is running.</p>");
    }
    let pending = (view.data_rows - view.baselines).max(0);
    out.push_str(&format!(
        "<p>Catalogue files: <b>{}</b>. With a checksum: <b>{}</b> ({} without). Least recently verified: <b>{}</b>. \
         Hashes confirmed in the off-host backup: <b>{}</b>.</p>",
        view.data_rows,
        view.baselines,
        pending,
        e(view.oldest.as_deref().unwrap_or("never")),
        view.confirmed
    ));
    for (title, rows) in [("Status", &view.by_status), ("Structure", &view.by_kind)] {
        out.push_str(&format!("<p>{title}: "));
        let parts: Vec<String> = rows
            .iter()
            .map(|(name, n)| format!("{} <b>{n}</b>", e(name)))
            .collect();
        out.push_str(&if parts.is_empty() {
            "none yet".to_owned()
        } else {
            parts.join(" &middot; ")
        });
        out.push_str("</p>");
    }
    out.push_str(&format!(
        "<form method=\"post\" action=\"/admin/fixity/run\"><input type=\"hidden\" name=\"csrf_token\" value=\"{}\">\
         <label>Files to read (0 = no cap) <input type=\"number\" name=\"limit\" min=\"0\" value=\"2000\"></label> \
         <label><input type=\"radio\" name=\"mode\" value=\"all\" checked> new files, then oldest verification</label> \
         <label><input type=\"radio\" name=\"mode\" value=\"new\"> new files only</label> \
         <button type=\"submit\"{}>Verify now</button></form>",
        e(csrf),
        if running { " disabled" } else { "" }
    ));
    out.push_str(
        "<p><a href=\"/admin/fixity/manifest.sha256\">Download manifest (sha256sum format)</a>: restore a copy, then \
         <code>cd library &amp;&amp; sha256sum -c manifest.sha256</code>.</p></section>",
    );
    if view.problems.is_empty() {
        out.push_str(
            "<section class=\"plain-section\"><h2>Problems</h2><p>None recorded.</p></section>",
        );
        return out;
    }
    out.push_str(&format!(
        "<section class=\"plain-section\"><h2>Problems (first {SHOWN})</h2><div class=\"plain-table-wrap\"><table>\
         <thead><tr><th>Book</th><th>Format</th><th>Status</th><th>Structure</th><th>File</th><th>Last read</th><th></th></tr></thead><tbody>"
    ));
    for problem in &view.problems {
        let accept = if problem.status == "changed" || problem.status == "corrupt" {
            format!(
                "<form method=\"post\" action=\"/admin/fixity/accept\" onsubmit=\"return confirm('Make the file as it is now the baseline?')\">\
                 <input type=\"hidden\" name=\"csrf_token\" value=\"{}\"><input type=\"hidden\" name=\"book\" value=\"{}\">\
                 <input type=\"hidden\" name=\"format\" value=\"{}\"><button type=\"submit\">Keep as is</button></form>",
                e(csrf),
                problem.book,
                e(&problem.format)
            )
        } else {
            String::new()
        };
        out.push_str(&format!(
            "<tr><td><a href=\"/admin/book/{id}\">{id}</a></td><td>{}</td><td>{}</td><td>{}</td><td title=\"recorded {} observed {}\">{}</td><td>{}</td><td>{accept}</td></tr>",
            e(&problem.format),
            e(&problem.status),
            e(&problem.kind),
            e(&problem.recorded[..12.min(problem.recorded.len())]),
            e(problem.observed.as_deref().map_or("-", |hash| &hash[..12.min(hash.len())])),
            e(&problem.rel_path),
            e(&problem.verified_at),
            id = problem.book
        ));
    }
    out.push_str("</tbody></table></div></section>");
    out
}

async fn page(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let admin = match require_admin(&state, &headers, "/admin/fixity", FORBIDDEN).await {
        Ok(admin) => admin,
        Err(response) => return *response,
    };
    let metadata = admin.settings.metadata_db();
    let task_state = state.clone();
    let view = tokio::task::spawn_blocking(move || load_view(&task_state, &metadata)).await;
    let running = state
        .queue()
        .tasks()
        .iter()
        .any(|task| task.name == JOB_NAME && !task.stat.dead());
    let csrf = csrf_value(&admin, &headers);
    let body = match view {
        Ok(Ok(view)) => render(&view, &csrf, running, &query),
        Ok(Err(error)) => format!(
            "<p role=\"alert\" class=\"alert flash-error\">{}</p>",
            e(&error)
        ),
        Err(_) => "<p role=\"alert\" class=\"alert flash-error\">The page failed.</p>".to_owned(),
    };
    let shell = auth_page::layout_htmx(
        &admin.settings.title,
        admin.locale,
        "Checksums",
        &body,
        &admin.name,
        &csrf,
        true,
    );
    let mut response = (StatusCode::OK, shell).into_response();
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

async fn form(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    body: &Bytes,
    path: &str,
) -> Result<(crate::admin::Admin, Vec<(String, String)>), Response> {
    let admin = require_admin(state, headers, path, FORBIDDEN)
        .await
        .map_err(|r| *r)?;
    let mut form = parse_form(&String::from_utf8_lossy(body));
    if let Some(token) = headers
        .get("x-csrftoken")
        .and_then(|value| value.to_str().ok())
        .filter(|token| !token.is_empty())
    {
        form.push(("csrf_token".to_owned(), token.to_owned()));
    }
    if !csrf_ok(state, headers, &form, &admin.secret, now()).await {
        return Err(redirect("/admin/fixity?csrf=1", None));
    }
    Ok((admin, form))
}

fn field<'a>(form: &'a [(String, String)], name: &str) -> Option<&'a str> {
    form.iter()
        .rev()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.trim())
}

async fn run(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Bytes) -> Response {
    let (admin, form) = match form(&state, &headers, &body, "/admin/fixity").await {
        Ok(value) => value,
        Err(response) => return response,
    };
    if state
        .queue()
        .tasks()
        .iter()
        .any(|task| task.name == JOB_NAME && !task.stat.dead())
    {
        return redirect("/admin/fixity?queued=1", None);
    }
    let settings = match state.settings().await {
        Ok(settings) => settings,
        Err(_) => return redirect("/admin/fixity?error=settings", None),
    };
    let mode = if field(&form, "mode") == Some("new") {
        Mode::New
    } else {
        Mode::All
    };
    let limit = field(&form, "limit")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(2000);
    state.queue().add(
        Some(&admin.name),
        FixityVerify::from_state(&state, &settings, mode, limit),
        false,
    );
    redirect("/admin/fixity?queued=1", None)
}

/// Make the file as it is now the baseline of one `(book, format)`, after an administrator has looked at it.
async fn accept(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Bytes) -> Response {
    let (admin, form) = match form(&state, &headers, &body, "/admin/fixity").await {
        Ok(value) => value,
        Err(response) => return response,
    };
    let (Some(book), Some(format)) = (
        field(&form, "book").and_then(|v| v.parse::<i64>().ok()),
        field(&form, "format").map(str::to_uppercase),
    ) else {
        return redirect("/admin/fixity?error=bad+request", None);
    };
    let settings = match state.settings().await {
        Ok(settings) => settings,
        Err(_) => return redirect("/admin/fixity?error=settings", None),
    };
    let (app_db, metadata, library) = (
        state.app_db.clone(),
        settings.metadata_db(),
        settings.book_path().to_path_buf(),
    );
    let fmt = format.clone();
    let outcome = tokio::task::spawn_blocking(move || -> Result<(), String> {
        let conn = rusqlite::Connection::open_with_flags(
            &metadata,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|error| error.to_string())?;
        let (folder, name): (String, String) = conn
            .query_row(
                "SELECT b.path, d.name FROM data d JOIN books b ON b.id = d.book WHERE d.book = ?1 AND upper(d.format) = ?2",
                rusqlite::params![book, fmt],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(|_| "no such file in the catalogue".to_owned())?;
        let path = fixity::find_file(&library, &folder, &name, &fmt)
            .ok_or_else(|| "the file is missing on disk".to_owned())?;
        let scan = fixity::scan_file(&path, &fmt.to_lowercase(), &|| false)
            .map_err(|error| error.to_string())?
            .ok_or("cancelled")?;
        let relative = path.strip_prefix(&library).unwrap_or(&path).to_string_lossy().into_owned();
        let db = fixity::open(&app_db).map_err(|error| error.to_string())?;
        fixity::upsert_baseline(&db, book, &fmt, &relative, &scan).map_err(|error| error.to_string())
    })
    .await;
    match outcome {
        Ok(Ok(())) => {
            crate::authdb::audit_resource(
                &state.app_db,
                admin.id,
                "fixity_accept",
                "book",
                Some(&book.to_string()),
                &format!("{format} baseline replaced by the file as it is"),
                "",
            );
            redirect("/admin/fixity?accepted=1", None)
        }
        Ok(Err(message)) => redirect(&format!("/admin/fixity?error={}", encode(&message)), None),
        Err(_) => redirect("/admin/fixity?error=failed", None),
    }
}

async fn manifest(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(response) =
        require_admin(&state, &headers, "/admin/fixity/manifest.sha256", FORBIDDEN).await
    {
        return *response;
    }
    let app_db = state.app_db.clone();
    match tokio::task::spawn_blocking(move || fixity::manifest(&app_db)).await {
        Ok(Ok(text)) => {
            let mut response = (StatusCode::OK, text).into_response();
            let h = response.headers_mut();
            h.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/plain; charset=utf-8"),
            );
            h.insert(
                header::CONTENT_DISPOSITION,
                HeaderValue::from_static("attachment; filename=\"manifest.sha256\""),
            );
            h.insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("private, no-store"),
            );
            response
        }
        _ => (StatusCode::INTERNAL_SERVER_ERROR, "manifest failed").into_response(),
    }
}
