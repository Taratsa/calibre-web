//! `/admin/config`: the basic configuration page, end to end. Server, logfile, feature, binary and security fields; the
//! login type is read-only here.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use rusqlite::Connection;
use std::path::PathBuf;
use std::sync::Arc;
use taratsa_backend::{AppState, router};
use tempfile::TempDir;
use tower::ServiceExt;

const KEY: &[u8] = b"fixture-secret-key-for-the-config-tests";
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
         UPDATE settings SET config_port = 8083, config_external_port = 8083, config_log_level = 20,
             config_logfile = '/dev/stdout', config_access_log = 1, config_access_logfile = '',
             config_upload_formats = 'epub,pdf', config_password_policy = 1, config_password_min_length = 8,
             config_login_type = 0, config_updatechannel = 0, config_binariesdir = '';
         INSERT INTO flask_settings (flask_session_key) VALUES (x'0707070707070707070707070707070707070707070707070707070707070707');
         INSERT INTO user (id, name, email, role, password, locale, sidebar_view, default_language, denied_tags, allowed_tags,
                           denied_column_value, allowed_column_value, view_settings, kobo_only_shelves_sync)
           VALUES (0, '__anonymous__', '__anonymous__@invalid', 0, '', 'en', 0, 'all', NULL, NULL, NULL, NULL, '{{}}', 0),
                  (1, 'adminzxc', 'a@example.org', 479, '{hash}', 'en', 4217, 'all', '', '', '', '', '{{}}', 0),
                  (2, 'Guest', 'no@email', 290, '', 'id', 20553, 'all', '', '', '', '', '{{}}', 0),
                  (4, 'hermes', 'h@example.org', 260, '{hash}', 'id', 4168, 'all', '', '', '', '', '{{}}', 0);
         INSERT INTO remote_auth_token (token_type, auth_token, user_id) VALUES (0, 'tok', 4);",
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

const FIELDS: &str = "config_port=8083&config_certfile=&config_keyfile=&config_updatechannel=0\
&config_trustedhosts=&config_log_level=20&config_logfile=/dev/stdout&config_access_log=on\
&config_access_logfile=&config_unicode_filename=on&config_embed_metadata=&config_uploading=on\
&config_upload_formats=EPUB%2Cpdf%2Cepub&config_anonbrowse=on&config_public_reg=&config_register_email=\
&config_remote_login=&config_kobo_sync=&config_kobo_proxy=&config_external_port=8083&config_use_goodreads=\
&config_goodreads_api_key=&config_googlebooks_api_key=&config_allow_reverse_proxy_header_login=\
&config_reverse_proxy_login_header_name=&config_login_type=0&config_binariesdir=&config_calibre=\
&config_kepubifypath=&config_rarfile_location=&config_ratelimiter=&config_limiter_uri=&config_limiter_options=\
&config_check_extensions=on&config_session=0&config_password_policy=on&config_password_min_length=8\
&config_password_number=on&config_password_lower=on&config_password_upper=on&config_password_character=\
&config_password_special=on";

#[tokio::test]
async fn the_page_shows_the_stored_settings_behind_the_admin_gate() {
    let f = fixture();
    let anonymous = request(&f, "GET", "/admin/config", None, None).await;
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
    let refused = request(&f, "GET", "/admin/config", Some(&hermes), None).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);

    let (session, _) = sign_in(&f, "adminzxc").await;
    let page = request(&f, "GET", "/admin/config", Some(&session), None).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("value=\"8083\""));
    assert!(page.body.contains("value=\"/dev/stdout\""));
    assert!(page.body.contains("value=\"epub,pdf\""));
    assert!(
        page.body
            .contains("name=\"config_password_policy\" checked")
    );
    assert!(page.body.contains("value=\"8\""));
    assert!(page.body.contains("name=\"config_login_type\" value=\"0\""));
}

#[tokio::test]
async fn saving_writes_the_fields_stamps_flask_and_audits() {
    let f = fixture();
    let (session, csrf) = sign_in(&f, "adminzxc").await;
    let before: i64 = row(&f, "SELECT stamp FROM rust_changes WHERE id = 1");
    let body = format!("csrf_token={csrf}&submit=submit&{FIELDS}");
    let reply = request(&f, "POST", "/admin/config", Some(&session), Some(body)).await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER);
    assert_eq!(
        reply.location(),
        "/admin/config?done=1",
        "nothing that needs a restart moved"
    );
    assert_eq!(
        row::<String>(&f, "SELECT config_upload_formats FROM settings"),
        "epub,pdf"
    );
    assert_eq!(
        row::<i64>(&f, "SELECT config_unicode_filename FROM settings"),
        1
    );
    assert_eq!(
        row::<i64>(&f, "SELECT config_check_extensions FROM settings"),
        1
    );
    // Turning remote login off deletes pending magic-link tokens; it was off in the form.
    assert_eq!(row::<i64>(&f, "SELECT COUNT(*) FROM remote_auth_token"), 0);
    assert_eq!(
        row::<i64>(&f, "SELECT stamp FROM rust_changes WHERE id = 1"),
        before + 1
    );
    let audits: i64 = row(
        &f,
        "SELECT COUNT(*) FROM audit_log WHERE resource_type = 'config' AND resource_id = 'basic'",
    );
    assert_eq!(audits, 1);
}

#[tokio::test]
async fn a_port_or_logfile_change_asks_for_a_restart() {
    let f = fixture();
    let (session, csrf) = sign_in(&f, "adminzxc").await;
    let body = format!(
        "csrf_token={csrf}&submit=submit&{}",
        FIELDS.replace("config_port=8083", "config_port=8099")
    );
    let reply = request(&f, "POST", "/admin/config", Some(&session), Some(body)).await;
    assert_eq!(reply.location(), "/admin/config?restart=1");
    assert_eq!(row::<i64>(&f, "SELECT config_port FROM settings"), 8099);
    let page = request(&f, "GET", "/admin/config?restart=1", Some(&session), None).await;
    assert!(page.body.contains("Mulai ulang kontainer"));
}

#[tokio::test]
async fn refusals_write_nothing() {
    let f = fixture();
    let (session, csrf) = sign_in(&f, "adminzxc").await;
    let before: i64 = row(&f, "SELECT stamp FROM rust_changes WHERE id = 1");
    let cases = [
        (
            FIELDS
                .replace("config_port=8083", "config_port=0")
                .to_string(),
            "Port+server+tidak+valid",
        ),
        (
            FIELDS
                .replace("config_certfile=", "config_certfile=/nope.pem")
                .to_string(),
            "Lokasi+certfile+tidak+valid",
        ),
        (
            FIELDS
                .replace("config_logfile=/dev/stdout", "config_logfile=/nope/x.log")
                .to_string(),
            "Lokasi+berkas+log",
        ),
        (
            FIELDS
                .replace("config_binariesdir=", "config_binariesdir=/nope")
                .to_string(),
            "Tidak+dapat+menemukan",
        ),
        (
            FIELDS
                .replace(
                    "config_password_min_length=8",
                    "config_password_min_length=0",
                )
                .to_string(),
            "Panjang+kata+sandi",
        ),
        (
            FIELDS
                .replace("config_login_type=0", "config_login_type=2")
                .to_string(),
            "Login+LDAP+dan+OAuth+diatur+di+halaman+Flask",
        ),
        (
            FIELDS
                .replace("config_updatechannel=0", "config_updatechannel=7")
                .to_string(),
            "Kanal+pembaruan",
        ),
    ];
    for (fields, expected) in cases {
        let body = format!("csrf_token={csrf}&submit=submit&{fields}");
        let reply = request(&f, "POST", "/admin/config", Some(&session), Some(body)).await;
        assert!(
            reply
                .location()
                .starts_with(&format!("/admin/config?error={expected}")),
            "{}",
            reply.location()
        );
    }
    assert_eq!(
        row::<i64>(&f, "SELECT stamp FROM rust_changes WHERE id = 1"),
        before,
        "a refused form writes nothing"
    );
    assert_eq!(row::<i64>(&f, "SELECT config_port FROM settings"), 8083);
    let without = request(
        &f,
        "POST",
        "/admin/config",
        Some(&session),
        Some(format!("csrf_token=wrong&{FIELDS}")),
    )
    .await;
    assert_eq!(without.location(), "/admin/config?error=csrf");
}
