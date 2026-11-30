//! `/admin/mailsettings`: the SMTP settings page, end to end. The password must come back readable for Flask, so the
//! sealing is checked with the same `.key`.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use rusqlite::Connection;
use std::path::PathBuf;
use std::sync::Arc;
use taratsa_backend::{AppState, router};
use tempfile::TempDir;
use tower::ServiceExt;

const KEY: &[u8] = b"fixture-secret-key-for-the-mail-tests";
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
         UPDATE settings SET mail_server = 'smtp.example.org', mail_port = 587, mail_use_ssl = 1,
             mail_login = 'pustaka', mail_from = 'pustaka@example.org', mail_size = 26214400,
             mail_password_e = NULL, mail_server_type = 0;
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
        "CREATE TABLE custom_columns (id INTEGER PRIMARY KEY, name TEXT, datatype TEXT, mark_for_delete INTEGER DEFAULT 0);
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

#[tokio::test]
async fn the_page_shows_the_smtp_settings_without_the_password() {
    let f = fixture();
    let anonymous = request(&f, "GET", "/admin/mailsettings", None, None).await;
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
    let refused = request(&f, "GET", "/admin/mailsettings", Some(&hermes), None).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);

    let (session, _) = sign_in(&f, "adminzxc").await;
    let page = request(&f, "GET", "/admin/mailsettings", Some(&session), None).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("value=\"smtp.example.org\""));
    assert!(page.body.contains("value=\"587\""));
    assert!(
        page.body
            .contains("<option value=\"1\" selected>STARTTLS</option>")
    );
    assert!(page.body.contains("value=\"pustaka\""));
    assert!(page.body.contains("value=\"pustaka@example.org\""));
    assert!(page.body.contains("value=\"25\""), "25 MB");
    // The password is never rendered (the field is empty); nothing is stored yet, so no placeholder either.
    assert!(
        page.body
            .contains("name=\"mail_password_e\" type=\"password\" value=\"\"")
    );
    assert!(!page.body.contains("(stored; leave blank to keep)"));
}

#[tokio::test]
async fn saving_writes_every_field_seals_the_password_and_audits() {
    let f = fixture();
    let (session, csrf) = sign_in(&f, "adminzxc").await;
    let before: i64 = row(&f, "SELECT stamp FROM rust_changes WHERE id = 1");
    let body = format!(
        "csrf_token={csrf}&submit=submit&mail_server=+smtp.baru.org+&mail_port=465&mail_use_ssl=2\
         &mail_login=surat&mail_password_e=r4hasia&mail_from=+kirim@baru.org+&mail_size=40"
    );
    let reply = request(
        &f,
        "POST",
        "/admin/mailsettings",
        Some(&session),
        Some(body),
    )
    .await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER);
    assert_eq!(reply.location(), "/admin/mailsettings?done=1");
    let conn = Connection::open(&f.app_db).unwrap();
    let (server, port, ssl, login, sealed, from, size): (String, i64, i64, String, Option<String>, String, i64) = conn
        .query_row(
            "SELECT mail_server, mail_port, mail_use_ssl, mail_login, mail_password_e, mail_from, mail_size FROM settings",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)),
        )
        .unwrap();
    assert_eq!((server.as_str(), port, ssl), ("smtp.baru.org", 465, 2));
    assert_eq!((login.as_str(), from.as_str()), ("surat", "kirim@baru.org"));
    assert_eq!(size, 40 * 1024 * 1024);
    // Flask's own Fernet key opens it: the column format is shared.
    let sealed = sealed.expect("a stored password");
    let key = std::fs::read_to_string(f.app_db.parent().unwrap().join(".key")).unwrap();
    let fernet = fernet::Fernet::new(key.trim()).unwrap();
    assert_eq!(fernet.decrypt(&sealed).unwrap(), b"r4hasia");
    assert_eq!(
        row::<i64>(&f, "SELECT stamp FROM rust_changes WHERE id = 1"),
        before + 1
    );
    let audits: i64 = row(
        &f,
        "SELECT COUNT(*) FROM audit_log WHERE resource_type = 'config' AND resource_id = 'mail'",
    );
    assert_eq!(audits, 1);
}

#[tokio::test]
async fn an_empty_password_keeps_the_stored_one_and_bad_values_write_nothing() {
    let f = fixture();
    let (session, csrf) = sign_in(&f, "adminzxc").await;
    // Store a password first.
    let body = format!(
        "csrf_token={csrf}&submit=submit&mail_server=smtp.example.org&mail_port=587&mail_use_ssl=1\
         &mail_login=pustaka&mail_password_e=pertama&mail_from=pustaka@example.org&mail_size=25"
    );
    request(
        &f,
        "POST",
        "/admin/mailsettings",
        Some(&session),
        Some(body),
    )
    .await;
    let sealed: Option<String> = row(&f, "SELECT mail_password_e FROM settings");
    let sealed = sealed.expect("a sealed password");
    // A second save with the field blank keeps it.
    let body = format!(
        "csrf_token={csrf}&submit=submit&mail_server=smtp.example.org&mail_port=587&mail_use_ssl=1\
         &mail_login=pustaka&mail_password_e=&mail_from=pustaka@example.org&mail_size=30"
    );
    request(
        &f,
        "POST",
        "/admin/mailsettings",
        Some(&session),
        Some(body),
    )
    .await;
    assert_eq!(
        row::<Option<String>>(&f, "SELECT mail_password_e FROM settings"),
        Some(sealed)
    );
    assert_eq!(
        row::<i64>(&f, "SELECT mail_size FROM settings"),
        30 * 1024 * 1024
    );

    let before: i64 = row(&f, "SELECT stamp FROM rust_changes WHERE id = 1");
    for (body, expected) in [
        (
            "mail_server=&mail_port=587&mail_use_ssl=1&mail_from=a@b&mail_size=25",
            "Nama+host+SMTP+wajib+diisi",
        ),
        (
            "mail_server=s&mail_port=0&mail_use_ssl=1&mail_from=a@b&mail_size=25",
            "Port+SMTP+tidak+valid",
        ),
        (
            "mail_server=s&mail_port=587&mail_use_ssl=9&mail_from=a@b&mail_size=25",
            "Enkripsi+tidak+valid",
        ),
        (
            "mail_server=s&mail_port=587&mail_use_ssl=1&mail_from=&mail_size=25",
            "Email+pengirim+wajib+diisi",
        ),
        (
            "mail_server=s&mail_port=587&mail_use_ssl=1&mail_from=a@b&mail_size=0",
            "Ukuran+lampiran+tidak+valid",
        ),
    ] {
        let reply = request(
            &f,
            "POST",
            "/admin/mailsettings",
            Some(&session),
            Some(format!("csrf_token={csrf}&submit=submit&{body}")),
        )
        .await;
        assert!(
            reply
                .location()
                .starts_with(&format!("/admin/mailsettings?error={expected}")),
            "{}",
            reply.location()
        );
    }
    assert_eq!(
        row::<i64>(&f, "SELECT stamp FROM rust_changes WHERE id = 1"),
        before,
        "a refused form writes nothing"
    );
    // Gmail buttons are not this page's.
    let gmail = request(
        &f,
        "POST",
        "/admin/mailsettings",
        Some(&session),
        Some(format!("csrf_token={csrf}&gmail=submit")),
    )
    .await;
    assert!(gmail.location().contains("Gmail"));
}

#[tokio::test]
async fn a_gmail_account_is_sent_back_to_flask() {
    let f = fixture();
    Connection::open(&f.app_db)
        .unwrap()
        .execute("UPDATE settings SET mail_server_type = 1", [])
        .unwrap();
    let (session, _) = sign_in(&f, "adminzxc").await;
    let page = request(&f, "GET", "/admin/mailsettings", Some(&session), None).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("lewat Gmail"));
    assert!(!page.body.contains("<form method=\"post\""));
}
