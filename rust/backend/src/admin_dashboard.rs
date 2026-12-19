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
use askama::Template;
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
    let app_db = state.app_db.clone();
    let newest = tokio::task::spawn_blocking(move || latest_torrents(&app_db))
        .await
        .unwrap_or_default();
    let torrents = crate::torrent_admin::table(&newest, &crate::seeder::fetch().await);
    let mut body = dashboard_body(&users, &csrf, notice, &torrents);
    body.push_str(&auth_page::upload_panel(admin.locale, &csrf));
    let upload = auth_page::upload_control(admin.locale, &admin.settings.upload_formats);
    let shell = auth_page::layout_htmx(
        &admin.settings.title,
        admin.locale,
        "Administration",
        &body,
        &admin.name,
        &csrf,
        true,
    );
    page(
        shell.replacen(
            "<nav class=\"plain-nav\" aria-label=\"Main navigation\">",
            &format!("<nav class=\"plain-nav\" aria-label=\"Main navigation\">{upload}"),
            1,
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

struct Job {
    path: &'static str,
    label: &'static str,
}

const JOBS: [Job; 8] = [
    Job {
        path: "/ocr/scan",
        label: "Precompute OCR cache",
    },
    Job {
        path: "/analysis/run",
        label: "Compute text analysis",
    },
    Job {
        path: "/sentiment/run",
        label: "Compute sentence tone",
    },
    Job {
        path: "/admin/entities/run",
        label: "Extract entity mentions",
    },
    Job {
        path: "/fulltext/run",
        label: "Rebuild full-text index",
    },
    Job {
        path: "/ajax/updateThumbnails",
        label: "Refresh thumbnail cache",
    },
    Job {
        path: "/metadata_backup",
        label: "Back up metadata",
    },
    Job {
        path: "/admin/gallery/scan",
        label: "Scan PDFs for photographs (Galeri)",
    },
];

impl UserRow {
    fn admin_label(&self) -> &'static str {
        if self.role & ROLE_ADMIN != 0 {
            "On"
        } else {
            "Off"
        }
    }

    fn upload_label(&self) -> &'static str {
        if self.role & (1 << 2) != 0 {
            "On"
        } else {
            "Off"
        }
    }
}

#[derive(Template)]
#[template(path = "admin_dashboard.html")]
struct DashboardTemplate<'a> {
    users: &'a [UserRow],
    jobs: &'a [Job],
    csrf: &'a str,
    notice: &'a str,
    torrents: &'a str,
}

/// The newest torrent (the full list is `/admin/torrent`).
fn latest_torrents(app_db: &std::path::Path) -> Vec<crate::torrent::Entry> {
    crate::torrent_admin::entries(app_db)
        .into_iter()
        .take(1)
        .collect()
}

fn dashboard_body(users: &[UserRow], csrf: &str, notice: &str, torrents: &str) -> String {
    DashboardTemplate {
        users,
        jobs: &JOBS,
        csrf,
        notice,
        torrents,
    }
    .render()
    .expect("rendering dashboard into a string cannot fail")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dashboard_escapes_user_data_and_csrf_and_renders_roles() {
        let users = [
            UserRow {
                id: 42,
                name: "<script>alert('x')</script>".into(),
                email: "\" onmouseover=\"evil&@example.test".into(),
                role: ROLE_ADMIN,
                downloads: 3,
            },
            UserRow {
                id: 7,
                name: "Uploader".into(),
                email: "u@example.test".into(),
                role: 1 << 2,
                downloads: 0,
            },
        ];
        let html = dashboard_body(&users, "\"/><script>evil&</script>", "<notice>", "");
        assert!(!html.contains("<script>alert('x')</script>"));
        assert!(html.contains("&#60;script&#62;alert(&#39;x&#39;)&#60;/script&#62;"));
        assert!(html.contains("&#34; onmouseover=&#34;evil&#38;@example.test"));
        assert!(html.contains("value=\"&#34;/&#62;&#60;script&#62;evil&#38;&#60;/script&#62;\""));
        assert!(html.contains("<p role=\"status\">&#60;notice&#62;</p>"));
        assert!(html.contains("/admin/user/42"));
        assert!(html.contains("<td>3</td><td>On</td><td>Off</td>"));
        assert!(html.contains("<td>0</td><td>Off</td><td>On</td>"));
    }

    #[test]
    fn dashboard_job_controls_post_to_their_routes() {
        let html = dashboard_body(&[], "token", "", "");
        for job in &JOBS {
            assert!(html.contains(&format!("hx-post=\"{}\" hx-target=\"next .job-result\" hx-swap=\"innerHTML\" hx-confirm=\"{}?\">{}</button><output class=\"job-result\" aria-live=\"polite\"></output>", job.path, job.label, job.label)));
        }
        assert_eq!(html.matches("hx-post=").count(), JOBS.len());
        assert!(html.contains("<form method=\"post\" action=\"/admin/rebuild\"><input type=\"hidden\" name=\"csrf_token\" value=\"token\">"));
        assert!(!html.contains("role=\"status\""));
    }
}
