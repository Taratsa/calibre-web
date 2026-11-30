//! Scheduled-task settings page against the real app schema.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use rusqlite::Connection;
use std::sync::Arc;
use taratsa_backend::{AppState, router};
use tempfile::TempDir;
use tower::ServiceExt;

const KEY: &[u8] = b"fixture-secret-key-for-schedule-admin";
const PASSWORD_HASH: &str = "scrypt:32768:8:1$1yLzFeV2rbxMEaDC$948a24aa72cd2c4e8a079a0417a5140870e49c11175916e081f85da20862a206b2b8a881e821aa50c92e5d6405bdd39939e36c2ee9463a9f93cf6a8e474d0180";

struct Fixture {
    app: axum::Router,
    app_db: std::path::PathBuf,
    _dir: TempDir,
}

fn fixture() -> Fixture {
    let dir = TempDir::new().unwrap();
    std::fs::write(
        dir.path().join(".key"),
        "MDEyMzQ1Njc4OWFiY2RlZjAxMjM0NTY3ODlhYmNkZWY=",
    )
    .unwrap();
    let app_db = dir.path().join("app.db");
    let conn = Connection::open(&app_db).unwrap();
    conn.execute_batch(include_str!("data/app_schema.sql"))
        .unwrap();
    conn.execute_batch(&format!(
        "INSERT INTO settings (id, config_calibre_dir, config_calibre_web_title, config_anonbrowse,
             config_default_role, config_default_show, config_default_locale, config_default_language,
             config_books_per_page, config_login_type, mail_server, schedule_start_time, schedule_duration,
             schedule_generate_book_covers, schedule_generate_series_covers, schedule_reconnect,
             schedule_metadata_backup, schedule_ocr_scan)
         VALUES (1, '{lib}', 'Pustaka', 1, 262, 4217, 'id', 'all', 30, 0, 'mail.example.org', 4, 10, 1, 0, 0, 1, 0);
         INSERT INTO flask_settings (flask_session_key) VALUES (x'0707070707070707070707070707070707070707070707070707070707070707');
         INSERT INTO user (id, name, email, role, password, locale, sidebar_view, default_language, denied_tags, allowed_tags,
                           denied_column_value, allowed_column_value, view_settings, kobo_only_shelves_sync)
           VALUES (0, '__anonymous__', '__anonymous__@invalid', 0, '', 'en', 0, 'all', NULL, NULL, NULL, NULL, '{{}}', 0),
                  (1, 'adminzxc', 'a@example.org', 479, '{hash}', 'en', 4217, 'all', '', '', '', '', '{{}}', 0),
                  (2, 'Guest', '', 290, '', 'id', 20553, 'all', '', '', '', '', '{{}}', 0),
                  (4, 'hermes', 'h@example.org', 260, '{hash}', 'id', 4168, 'all', '', '', '', '', '{{}}', 0);",
        lib = dir.path().join("library").display(), hash = PASSWORD_HASH,
    )).unwrap();
    drop(conn);
    taratsa_backend::authdb::ensure_schema(&app_db);
    let mut state = Arc::new(AppState::new(app_db.clone(), 1));
    Arc::get_mut(&mut state).unwrap().secret_key_override = Some(KEY.to_vec());
    Fixture {
        app: router(state),
        app_db,
        _dir: dir,
    }
}

struct Reply {
    status: StatusCode,
    headers: axum::http::HeaderMap,
    body: String,
}
impl Reply {
    fn cookie(&self) -> String {
        self.headers
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .map(|v| v.split(';').next().unwrap().to_owned())
            .find(|v| !v.ends_with('='))
            .unwrap()
    }
    fn csrf(&self) -> String {
        let marker = "name=\"csrf_token\" value=\"";
        let i = self.body.find(marker).unwrap() + marker.len();
        self.body[i..].split('"').next().unwrap().to_owned()
    }
    fn location(&self) -> &str {
        self.headers
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
    }
}

async fn req(
    f: &Fixture,
    method: &str,
    path: &str,
    cookie: Option<&str>,
    body: Option<String>,
) -> Reply {
    let mut b = Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, "pustaka.example")
        .header(header::USER_AGENT, "schedule-tests");
    if let Some(c) = cookie {
        b = b.header(header::COOKIE, c);
    }
    let body = match body {
        Some(x) => {
            b = b.header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
            Body::from(x)
        }
        None => Body::empty(),
    };
    let r = f.app.clone().oneshot(b.body(body).unwrap()).await.unwrap();
    let (p, b) = r.into_parts();
    Reply {
        status: p.status,
        headers: p.headers,
        body: String::from_utf8_lossy(&b.collect().await.unwrap().to_bytes()).into_owned(),
    }
}
async fn login(f: &Fixture) -> (String, String) {
    let p = req(f, "GET", "/login", None, None).await;
    let c = p.cookie();
    let r = req(
        f,
        "POST",
        "/login",
        Some(&c),
        Some(format!(
            "username=adminzxc&password=correct+horse&csrf_token={}&next=%2Fadmin%2Fscheduledtasks",
            p.csrf()
        )),
    )
    .await;
    let s = r.cookie();
    let p = req(f, "GET", "/admin/scheduledtasks", Some(&s), None).await;
    (s, p.csrf())
}
fn row<T: rusqlite::types::FromSql>(f: &Fixture, sql: &str) -> T {
    Connection::open(&f.app_db)
        .unwrap()
        .query_row(sql, [], |r| r.get(0))
        .unwrap()
}

#[tokio::test]
async fn the_schedule_page_renders_and_saves_all_flags() {
    let f = fixture();
    let anon = req(&f, "GET", "/admin/scheduledtasks", None, None).await;
    assert_eq!(anon.status, StatusCode::SEE_OTHER);
    let (session, csrf) = login(&f).await;
    let page = req(&f, "GET", "/admin/scheduledtasks", Some(&session), None).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("value=\"4\" selected"));
    assert!(page.body.contains("value=\"10\" selected"));
    assert!(
        page.body
            .contains("name=\"schedule_generate_book_covers\" checked")
    );
    let body = format!(
        "csrf_token={csrf}&schedule_start_time=7&schedule_duration=25&schedule_generate_book_covers=&schedule_generate_series_covers=on&schedule_reconnect=on&schedule_metadata_backup=&schedule_ocr_scan=on"
    );
    let saved = req(
        &f,
        "POST",
        "/admin/scheduledtasks",
        Some(&session),
        Some(body),
    )
    .await;
    assert_eq!(saved.location(), "/admin/scheduledtasks?done=1");
    assert_eq!(
        row::<i64>(&f, "SELECT schedule_start_time FROM settings"),
        7
    );
    assert_eq!(row::<i64>(&f, "SELECT schedule_duration FROM settings"), 25);
    assert_eq!(
        row::<i64>(&f, "SELECT schedule_generate_book_covers FROM settings"),
        0
    );
    assert_eq!(
        row::<i64>(&f, "SELECT schedule_generate_series_covers FROM settings"),
        1
    );
    assert_eq!(row::<i64>(&f, "SELECT schedule_reconnect FROM settings"), 1);
    assert_eq!(
        row::<i64>(&f, "SELECT schedule_metadata_backup FROM settings"),
        0
    );
    assert_eq!(row::<i64>(&f, "SELECT schedule_ocr_scan FROM settings"), 1);
    assert_eq!(
        row::<i64>(
            &f,
            "SELECT COUNT(*) FROM audit_log WHERE resource_type='config' AND resource_id='scheduled_tasks'"
        ),
        1
    );
}

#[tokio::test]
async fn bad_values_and_csrf_write_nothing() {
    let f = fixture();
    let (s, c) = login(&f).await;
    let before = row::<i64>(&f, "SELECT stamp FROM rust_changes WHERE id=1");
    for body in [
        format!("csrf_token={c}&schedule_start_time=24&schedule_duration=10"),
        format!("csrf_token={c}&schedule_start_time=4&schedule_duration=0"),
        "csrf_token=bad&schedule_start_time=4&schedule_duration=10".to_owned(),
    ] {
        let r = req(&f, "POST", "/admin/scheduledtasks", Some(&s), Some(body)).await;
        assert_eq!(r.status, StatusCode::SEE_OTHER);
    }
    assert_eq!(
        row::<i64>(&f, "SELECT stamp FROM rust_changes WHERE id=1"),
        before
    );
    assert_eq!(
        row::<i64>(&f, "SELECT schedule_start_time FROM settings"),
        4
    );
}
