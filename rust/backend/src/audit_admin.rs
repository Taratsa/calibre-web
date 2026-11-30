//! `/admin/audit_log`: the administrator's read-only view of `audit_log`, a port of `view_audit_log` and
//! `plain_audit_log.html`. Newest first, 50 rows a page, the page links Flask draws (first, last, two either side, `…`
//! for a gap). The time is the stored text cut to whole seconds (`strftime('%Y-%m-%d %H:%M:%S')`), the user is the
//! account's name or "Unknown" once the account is gone (audit rows outlive their user).

use crate::admin::{Admin, require_admin};
use crate::download::escape_html as e;
use crate::twofa::page;
use crate::{AppState, auth_page, authdb};
use axum::Router;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::get;
use std::collections::HashMap;
use std::sync::Arc;

const PER_PAGE: i64 = 50;

pub fn routes() -> Router<Arc<AppState>> {
    Router::new().route("/admin/audit_log", get(audit_log))
}

const FORBIDDEN: (&str, &str) = (
    "Only administrators can read the audit log.",
    "Hanya administrator yang dapat membaca log audit.",
);

#[derive(Debug, PartialEq, Eq)]
pub struct Entry {
    pub created: String,
    pub user: Option<String>,
    pub action: String,
    pub resource_type: String,
    pub resource_id: String,
    pub details: String,
    pub ip_address: String,
}

/// The stored `YYYY-MM-DD HH:MM:SS.ffffff` as `strftime('%Y-%m-%d %H:%M:%S')` shows it.
pub fn seconds(created: &str) -> &str {
    created.get(..19).unwrap_or(created)
}

/// `(rows, total)` of one page; `page` is 1-based.
pub fn read_page(
    app_db: &std::path::Path,
    page_number: i64,
) -> rusqlite::Result<(Vec<Entry>, i64)> {
    let conn = authdb::open(app_db)?;
    let total: i64 = conn.query_row("SELECT COUNT(*) FROM audit_log", [], |row| row.get(0))?;
    let mut statement = conn.prepare(
        "SELECT a.created, u.name, a.action, a.resource_type, a.resource_id, a.details, a.ip_address
         FROM audit_log a LEFT JOIN user u ON u.id = a.user_id
         ORDER BY a.created DESC, a.id DESC LIMIT ?1 OFFSET ?2",
    )?;
    let text = |row: &rusqlite::Row<'_>, i: usize| -> rusqlite::Result<String> {
        row.get::<_, Option<String>>(i)
            .map(Option::unwrap_or_default)
    };
    let rows = statement
        .query_map([PER_PAGE, (page_number.max(1) - 1) * PER_PAGE], |row| {
            Ok(Entry {
                created: text(row, 0)?,
                user: row.get::<_, Option<String>>(1)?,
                action: text(row, 2)?,
                resource_type: text(row, 3)?,
                resource_id: text(row, 4)?,
                details: text(row, 5)?,
                ip_address: text(row, 6)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok((rows, total))
}

/// Which page numbers `plain_audit_log.html` links: 1, the last, and two either side of the current one. `None` is a
/// gap shown once as `…`.
pub fn window(current: i64, pages: i64) -> Vec<Option<i64>> {
    let mut out = Vec::new();
    let mut gap = false;
    for p in 1..=pages {
        if p == 1 || p == pages || (p >= current - 2 && p <= current + 2) {
            gap = false;
            out.push(Some(p));
        } else if !gap {
            gap = true;
            out.push(None);
        }
    }
    out
}

fn render(
    admin: &Admin,
    labels: &crate::opds::Labels,
    rows: &[Entry],
    total: i64,
    current: i64,
) -> String {
    let l = |msgid: &str| e(labels.text(msgid));
    let pages = (total + PER_PAGE - 1) / PER_PAGE;
    let mut body = format!(
        "<h1 class=\"plain-title\">{} <span class=\"plain-muted\">({} {})</span></h1>\n<div class=\"plain-table-wrap\">\n<table>\n<thead><tr><th>{}</th><th>{}</th><th>{}</th><th>{}</th><th>{}</th><th>{}</th><th>{}</th></tr></thead>\n<tbody>\n",
        l("Audit Log"),
        total,
        l("entries"),
        l("Time"),
        l("User"),
        l("Action"),
        l("Resource Type"),
        l("Resource ID"),
        l("Details"),
        l("IP Address"),
    );
    if rows.is_empty() {
        body.push_str(&format!(
            "<tr><td colspan=\"7\" class=\"plain-muted\">{}</td></tr>\n",
            l("No audit log entries")
        ));
    }
    for entry in rows {
        body.push_str(&format!(
            "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>\n",
            e(seconds(&entry.created)),
            entry.user.as_deref().map_or_else(|| l("Unknown"), e),
            e(&entry.action),
            e(&entry.resource_type),
            e(&entry.resource_id),
            e(&entry.details),
            e(&entry.ip_address),
        ));
    }
    body.push_str("</tbody>\n</table>\n</div>\n");
    if pages > 1 {
        body.push_str(&format!(
            "<nav class=\"plain-actions\" aria-label=\"{}\">",
            l("Pagination")
        ));
        if current > 1 {
            body.push_str(&format!(
                "<a class=\"button\" rel=\"prev\" href=\"/admin/audit_log?page={}\" aria-label=\"{}\">&laquo;</a>",
                current - 1,
                l("Previous")
            ));
        }
        for item in window(current, pages) {
            match item {
                Some(p) if p == current => body.push_str(&format!(
                    "<span class=\"plain-badge\" aria-current=\"page\">{p}</span>"
                )),
                Some(p) => body.push_str(&format!(
                    "<a class=\"button\" href=\"/admin/audit_log?page={p}\">{p}</a>"
                )),
                None => body.push_str("<span class=\"plain-muted\">&hellip;</span>"),
            }
        }
        if current < pages {
            body.push_str(&format!(
                "<a class=\"button\" rel=\"next\" href=\"/admin/audit_log?page={}\" aria-label=\"{}\">&raquo;</a>",
                current + 1,
                l("Next")
            ));
        }
        body.push_str("</nav>\n");
    }
    auth_page::layout(
        &admin.settings.title,
        admin.locale,
        labels.text("Audit Log"),
        &body,
        None,
        Some(&admin.name),
    )
}

async fn audit_log(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let admin = match require_admin(&state, &headers, "/admin/audit_log", FORBIDDEN).await {
        Ok(admin) => admin,
        Err(response) => return *response,
    };
    let current = query
        .get("page")
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(1)
        .max(1);
    let app_db = state.app_db.clone();
    let read = tokio::task::spawn_blocking(move || read_page(&app_db, current))
        .await
        .expect("db task");
    let Ok((rows, total)) = read else {
        return page(
            auth_page::notice_page(
                &admin.settings.title,
                admin.locale,
                "500",
                "The audit log cannot be read.",
                Some(("/admin/view", "Admin")),
            ),
            StatusCode::INTERNAL_SERVER_ERROR,
        );
    };
    let labels = crate::opds::Labels::for_locale(
        &state
            .static_directory
            .parent()
            .map_or_else(|| "translations".into(), |dir| dir.join("translations")),
        admin.locale,
    );
    page(
        render(&admin, &labels, &rows, total, current),
        StatusCode::OK,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_time_is_cut_to_whole_seconds() {
        assert_eq!(seconds("2026-11-30 05:03:35.993670"), "2026-11-30 05:03:35");
        assert_eq!(seconds("2026-11-30 05:03:35"), "2026-11-30 05:03:35");
        assert_eq!(seconds(""), "");
        assert_eq!(seconds("short"), "short");
    }

    /// Flask's template, applied to a few current pages.
    #[test]
    fn the_page_window_is_first_last_and_two_either_side() {
        let shown = |current, pages| -> String {
            window(current, pages)
                .iter()
                .map(|p| p.map_or("…".to_owned(), |n| n.to_string()))
                .collect::<Vec<_>>()
                .join(" ")
        };
        assert_eq!(shown(1, 3), "1 2 3");
        assert_eq!(shown(1, 10), "1 2 3 … 10");
        assert_eq!(shown(5, 10), "1 … 3 4 5 6 7 … 10");
        assert_eq!(shown(10, 10), "1 … 8 9 10");
        assert_eq!(shown(458, 458), "1 … 456 457 458");
    }
}
