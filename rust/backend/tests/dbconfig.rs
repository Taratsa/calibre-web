//! `/admin/dbconfig`: the library location, with the destructive library switch behind a confirmation POST. The library
//! is a throwaway folder with a `library_id` row.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use rusqlite::Connection;
use std::path::PathBuf;
use std::sync::Arc;
use taratsa_backend::{AppState, router};
use tempfile::TempDir;
use tower::ServiceExt;

const KEY: &[u8] = b"fixture-secret-key-for-the-dbconfig-tests";
const FERNET_KEY: &str = "MDEyMzQ1Njc4OWFiY2RlZjAxMjM0NTY3ODlhYmNkZWY=";
const PASSWORD_HASH: &str = "scrypt:32768:8:1$1yLzFeV2rbxMEaDC$948a24aa72cd2c4e8a079a0417a5140870e49c11175916e081f85da20862a206b2b8a881e821aa50c92e5d6405bdd39939e36c2ee9463a9f93cf6a8e474d0180";

struct Fixture {
    app: axum::Router,
    app_db: PathBuf,
    _dir: TempDir,
}

fn fixture() -> Fixture {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join(".key"), FERNET_KEY).unwrap();
    let app_db = dir.path().join("app.db");
    let conn = Connection::open(&app_db).unwrap();
    conn.execute_batch(include_str!("data/app_schema.sql"))
        .unwrap();
    conn.execute_batch(&format!(
        "INSERT INTO settings (id, mail_server, config_calibre_dir, config_calibre_web_title, config_anonbrowse,
             config_default_role, config_default_show, config_default_locale, config_default_language, config_uploading,
             config_allowed_tags, config_denied_tags, config_allowed_column_value, config_denied_column_value,
             config_books_per_page, config_random_books, config_authors_max, config_theme, config_columns_to_ignore,
             config_read_column, config_restricted_column, config_title_regex, config_login_type,
             mail_server, mail_port, mail_use_ssl, mail_login, mail_password_e, mail_from, mail_size, mail_server_type)
         VALUES (1, 'mail.example.org', '{lib}', 'Pustaka', 1, 262, 4217, 'id', 'all', 1,
                 'Seed', 'Junk', 'Sastra', '', 30, 10, 0, 1, '', 0, 0, '', 0,
                 'smtp.example.org', 587, 1, 'pustaka', NULL, 'pustaka@example.org', 26214400, 0);
         UPDATE settings SET config_calibre_uuid = '11111111-1111-1111-1111-111111111111',
             config_calibre_split = 0, config_calibre_split_dir = '', config_use_google_drive = 0;
         INSERT INTO flask_settings (flask_session_key) VALUES (x'0707070707070707070707070707070707070707070707070707070707070707');
         INSERT INTO user (id, name, email, role, password, locale, sidebar_view, default_language, denied_tags, allowed_tags,
                           denied_column_value, allowed_column_value, view_settings, kobo_only_shelves_sync)
           VALUES (0, '__anonymous__', '__anonymous__@invalid', 0, '', 'en', 0, 'all', NULL, NULL, NULL, NULL, '{{}}', 0),
                  (1, 'adminzxc', 'a@example.org', 479, '{hash}', 'en', 4217, 'all', '', '', '', '', '{{}}', 0),
                  (2, 'Guest', 'no@email', 290, '', 'id', 20553, 'all', '', '', '', '', '{{}}', 0),
                  (4, 'hermes', 'h@example.org', 260, '{hash}', 'id', 4168, 'all', '', '', '', '', '{{}}', 0);",
        lib = dir.path().join("library").display(),
        hash = PASSWORD_HASH,
    ))
    .unwrap();
    drop(conn);
    taratsa_backend::authdb::ensure_schema(&app_db);
    std::fs::create_dir_all(dir.path().join("library")).unwrap();
    let meta = Connection::open(dir.path().join("library/metadata.db")).unwrap();
    meta.execute_batch(
        "CREATE TABLE library_id (id INTEGER PRIMARY KEY, uuid TEXT);
         INSERT INTO library_id VALUES (1, '11111111-1111-1111-1111-111111111111');
         CREATE TABLE custom_columns (id INTEGER PRIMARY KEY, name TEXT, datatype TEXT, mark_for_delete INTEGER DEFAULT 0);
         INSERT INTO custom_columns (id, name, datatype, mark_for_delete) VALUES
            (1, 'Read flag', 'bool', 0), (2, 'Access', 'text', 0), (3, 'Gone', 'bool', 1), (4, 'Count', 'int', 0);
         CREATE TABLE languages (id INTEGER PRIMARY KEY, lang_code TEXT);
         CREATE TABLE books (id INTEGER PRIMARY KEY, title TEXT);
         CREATE TABLE books_languages_link (id INTEGER PRIMARY KEY, book INTEGER, lang_code INTEGER);
         INSERT INTO languages VALUES (1, 'ind'), (2, 'eng');
         INSERT INTO books VALUES (1, 'x'), (2, 'y'), (3, 'z');
         INSERT INTO books_languages_link (book, lang_code) VALUES (1, 1), (2, 2);",
    )
    .unwrap();
    Connection::open(&app_db)
        .unwrap()
        .execute_batch(
            "INSERT INTO shelf (id, name, is_public, user_id) VALUES (10, 'Rak', 0, 4);
             INSERT INTO book_shelf_link (book_id, shelf) VALUES (7, 10);
             INSERT INTO downloads (book_id, user_id) VALUES (7, 4);
             INSERT INTO archived_book (user_id, book_id, is_archived) VALUES (4, 7, 1);
             INSERT INTO thumbnail (entity_id, type, resolution) VALUES (7, 1, 1), (7, 2, 1);",
        )
        .unwrap();
    let mut state = Arc::new(AppState::new(app_db.clone(), 1));
    {
        let state = Arc::get_mut(&mut state).unwrap();
        state.secret_key_override = Some(KEY.to_vec());
        state.proxy_url = "http://127.0.0.1:1".into();
        state.umami_url = None;
    }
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
    fn cookie(&self) -> Option<String> {
        self.headers
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .map(|c| c.split(';').next().unwrap_or("").to_owned())
            .find(|pair| !pair.ends_with('='))
    }

    fn location(&self) -> &str {
        self.headers
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
    }

    fn csrf(&self) -> String {
        let marker = "name=\"csrf_token\" value=\"";
        let start = self.body.find(marker).expect("a CSRF token") + marker.len();
        self.body[start..].split('"').next().unwrap().to_owned()
    }
}

async fn request(
    f: &Fixture,
    method: &str,
    uri: &str,
    cookie: Option<&str>,
    body: Option<String>,
) -> Reply {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, "pustaka.example")
        .header(header::USER_AGENT, "viewconfig-tests")
        .header("x-forwarded-for", "203.0.113.7");
    if let Some(cookie) = cookie {
        builder = builder.header(header::COOKIE, cookie);
    }
    let body = match body {
        Some(body) => {
            builder = builder.header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
            Body::from(body)
        }
        None => Body::empty(),
    };
    let response = f
        .app
        .clone()
        .oneshot(builder.body(body).unwrap())
        .await
        .unwrap();
    let (parts, body) = response.into_parts();
    Reply {
        status: parts.status,
        headers: parts.headers,
        body: String::from_utf8_lossy(&body.collect().await.unwrap().to_bytes()).into_owned(),
    }
}

async fn sign_in(f: &Fixture, user: &str) -> (String, String) {
    let page = request(f, "GET", "/login?next=%2Fadmin%2Fviewconfig", None, None).await;
    let cookie = page.cookie().expect("a session cookie");
    let csrf = page.csrf();
    let response = request(
        f,
        "POST",
        "/login",
        Some(&cookie),
        Some(format!(
            "username={user}&password=correct+horse&csrf_token={csrf}&next=%2Fadmin%2Fviewconfig"
        )),
    )
    .await;
    assert_eq!(response.status, StatusCode::FOUND, "{}", response.body);
    let session = response.cookie().expect("session cookie");
    let page = request(f, "GET", "/admin/viewconfig", Some(&session), None).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    (session, page.csrf())
}

fn row<T: rusqlite::types::FromSql>(f: &Fixture, sql: &str) -> T {
    Connection::open(&f.app_db)
        .unwrap()
        .query_row(sql, [], |r| r.get(0))
        .unwrap()
}

/// A second library folder whose `library_id` uuid differs from the stored one.
fn other_library(dir: &std::path::Path) -> std::path::PathBuf {
    let path = dir.join("other-library");
    std::fs::create_dir_all(&path).unwrap();
    let conn = Connection::open(path.join("metadata.db")).unwrap();
    conn.execute_batch(
        "CREATE TABLE library_id (id INTEGER PRIMARY KEY, uuid TEXT);
         INSERT INTO library_id VALUES (1, '22222222-2222-2222-2222-222222222222');",
    )
    .unwrap();
    path
}

#[tokio::test]
async fn the_page_shows_the_current_library_and_the_gate_holds() {
    let f = fixture();
    let anonymous = request(&f, "GET", "/admin/dbconfig", None, None).await;
    assert_eq!(anonymous.status, StatusCode::SEE_OTHER);
    assert!(anonymous.location().starts_with("/login?next="));

    let page = request(&f, "GET", "/login", None, None).await;
    let cookie = page.cookie().unwrap();
    let csrf = page.csrf();
    let reply = request(
        &f,
        "POST",
        "/login",
        Some(&cookie),
        Some(format!(
            "username=hermes&password=correct+horse&csrf_token={csrf}&next=%2F"
        )),
    )
    .await;
    let hermes = reply.cookie().unwrap();
    let refused = request(&f, "GET", "/admin/dbconfig", Some(&hermes), None).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);

    let (session, _) = sign_in(&f, "adminzxc").await;
    let page = request(&f, "GET", "/admin/dbconfig", Some(&session), None).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains(&format!(
        "value=\"{}\"",
        f._dir.path().join("library").display()
    )));
    assert!(!page.body.contains("name=\"confirm\""));
}

#[tokio::test]
async fn the_same_library_saves_without_deleting_anything() {
    let f = fixture();
    let (session, csrf) = sign_in(&f, "adminzxc").await;
    let body = format!(
        "csrf_token={csrf}&config_calibre_dir={}&config_calibre_split_dir=",
        f._dir.path().join("library").display()
    );
    let reply = request(&f, "POST", "/admin/dbconfig", Some(&session), Some(body)).await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER);
    assert_eq!(reply.location(), "/admin/dbconfig?done=1");
    assert_eq!(
        row::<i64>(&f, "SELECT COUNT(*) FROM downloads"),
        1,
        "nothing cleared"
    );
    assert_eq!(row::<i64>(&f, "SELECT COUNT(*) FROM thumbnail"), 2);
    let audits: i64 = row(
        &f,
        "SELECT COUNT(*) FROM audit_log WHERE resource_type = 'config' AND resource_id = 'database'",
    );
    assert_eq!(audits, 1);
}

#[tokio::test]
async fn a_different_library_asks_first_and_only_confirm_yes_clears_state() {
    let f = fixture();
    let other = other_library(f._dir.path());
    Connection::open(&f.app_db)
        .unwrap()
        .execute(
            "UPDATE settings SET config_allowed_tags = 'Seed', config_read_column = 1",
            [],
        )
        .unwrap();
    let (session, csrf) = sign_in(&f, "adminzxc").await;
    let body = format!("csrf_token={csrf}&config_calibre_dir={}", other.display());
    let asked = request(
        &f,
        "POST",
        "/admin/dbconfig",
        Some(&session),
        Some(body.clone()),
    )
    .await;
    assert_eq!(asked.status, StatusCode::OK);
    assert!(asked.body.contains("name=\"confirm\" value=\"yes\""));
    assert!(!asked.body.contains("2222"));
    // Nothing written yet.
    assert_eq!(
        row::<String>(&f, "SELECT config_calibre_dir FROM settings"),
        f._dir.path().join("library").display().to_string()
    );
    assert_eq!(row::<i64>(&f, "SELECT COUNT(*) FROM downloads"), 1);

    let confirmed = format!("{body}&confirm=yes");
    let reply = request(
        &f,
        "POST",
        "/admin/dbconfig",
        Some(&session),
        Some(confirmed),
    )
    .await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER);
    assert_eq!(reply.location(), "/admin/dbconfig?done=changed");
    assert_eq!(
        row::<String>(&f, "SELECT config_calibre_dir FROM settings"),
        other.display().to_string()
    );
    assert_eq!(
        row::<String>(&f, "SELECT config_calibre_uuid FROM settings"),
        "22222222-2222-2222-2222-222222222222"
    );
    for table in ["downloads", "archived_book", "book_shelf_link"] {
        assert_eq!(
            row::<i64>(&f, &format!("SELECT COUNT(*) FROM {table}")),
            0,
            "{table}"
        );
    }
    // Flask's `delete_all_thumbnails` clears COVER rows only (type 1); a series thumbnail (type 2) stays.
    assert_eq!(
        row::<i64>(&f, "SELECT COUNT(*) FROM thumbnail WHERE type = 1"),
        0
    );
    assert_eq!(
        row::<i64>(&f, "SELECT COUNT(*) FROM thumbnail WHERE type = 2"),
        1
    );
    assert_eq!(
        row::<String>(&f, "SELECT config_allowed_tags FROM settings"),
        ""
    );
    assert_eq!(row::<i64>(&f, "SELECT config_read_column FROM settings"), 0);
    let audits: i64 = row(
        &f,
        "SELECT COUNT(*) FROM audit_log WHERE resource_type = 'config' AND resource_id = 'database'",
    );
    assert_eq!(audits, 1);
}

#[tokio::test]
async fn an_invalid_path_or_an_unconfirmed_csrf_writes_nothing() {
    let f = fixture();
    let (session, csrf) = sign_in(&f, "adminzxc").await;
    let before: i64 = row(&f, "SELECT stamp FROM rust_changes WHERE id = 1");
    let reply = request(
        &f,
        "POST",
        "/admin/dbconfig",
        Some(&session),
        Some(format!(
            "csrf_token={csrf}&config_calibre_dir=/nope/nowhere"
        )),
    )
    .await;
    assert!(
        reply.location().starts_with("/admin/dbconfig?error="),
        "{}",
        reply.location()
    );
    // A directory with no metadata.db is refused too, and /metadata.db is stripped before the check.
    let empty = f._dir.path().join("empty");
    std::fs::create_dir_all(&empty).unwrap();
    let reply = request(
        &f,
        "POST",
        "/admin/dbconfig",
        Some(&session),
        Some(format!(
            "csrf_token={csrf}&config_calibre_dir={}",
            empty.display()
        )),
    )
    .await;
    assert!(reply.location().starts_with("/admin/dbconfig?error="));
    let without = request(
        &f,
        "POST",
        "/admin/dbconfig",
        Some(&session),
        Some("config_calibre_dir=/x".to_owned()),
    )
    .await;
    assert_eq!(without.location(), "/admin/dbconfig?error=csrf");
    assert_eq!(
        row::<i64>(&f, "SELECT stamp FROM rust_changes WHERE id = 1"),
        before
    );

    // A split path that does not exist is refused.
    let reply = request(
        &f,
        "POST",
        "/admin/dbconfig",
        Some(&session),
        Some(format!(
            "csrf_token={csrf}&config_calibre_dir={}&config_calibre_split=on&config_calibre_split_dir=/nope",
            f._dir.path().join("library").display()
        )),
    )
    .await;
    assert!(reply.location().starts_with("/admin/dbconfig?error="));
}
