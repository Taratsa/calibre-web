//! `/admin/viewconfig`: the UI configuration form and the new-account restriction templates, end to end against the real
//! schema. The library is a throwaway folder.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use rusqlite::Connection;
use std::path::PathBuf;
use std::sync::Arc;
use taratsa_backend::{AppState, router};
use tempfile::TempDir;
use tower::ServiceExt;

const KEY: &[u8] = b"fixture-secret-key-for-the-viewconfig-tests";
const PASSWORD_HASH: &str = "scrypt:32768:8:1$1yLzFeV2rbxMEaDC$948a24aa72cd2c4e8a079a0417a5140870e49c11175916e081f85da20862a206b2b8a881e821aa50c92e5d6405bdd39939e36c2ee9463a9f93cf6a8e474d0180";

struct Fixture {
    app: axum::Router,
    app_db: PathBuf,
    _dir: TempDir,
}

fn fixture() -> Fixture {
    let dir = TempDir::new().unwrap();
    std::fs::write(
        dir.path().join(".key"),
        "Rk5GdE1hb0l5bFZaS3pXT0h6bFFqS2VWbU9Pc0pYc0k=",
    )
    .unwrap();
    let app_db = dir.path().join("app.db");
    let conn = Connection::open(&app_db).unwrap();
    conn.execute_batch(include_str!("data/app_schema.sql"))
        .unwrap();
    conn.execute_batch(&format!(
        "INSERT INTO settings (id, mail_server, config_calibre_dir, config_calibre_web_title, config_anonbrowse,
             config_default_role, config_default_show, config_default_locale, config_default_language, config_uploading,
             config_allowed_tags, config_denied_tags, config_allowed_column_value, config_denied_column_value,
             config_books_per_page, config_random_books, config_authors_max, config_theme, config_columns_to_ignore,
             config_read_column, config_restricted_column, config_title_regex, config_login_type)
         VALUES (1, 'mail.example.org', '{lib}', 'Pustaka', 1, 262, 4217, 'id', 'all', 1,
                 'Seed', 'Junk', 'Sastra', '', 30, 10, 0, 1, '', 0, 0, '', 0);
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
async fn the_page_shows_the_stored_settings_and_only_valid_columns() {
    let f = fixture();
    let anonymous = request(&f, "GET", "/admin/viewconfig", None, None).await;
    assert_eq!(anonymous.status, StatusCode::SEE_OTHER);
    assert!(anonymous.location().starts_with("/login?next="));

    let hermes = sign_in_expect_forbidden(&f).await;
    assert!(hermes);

    let admin = request(&f, "GET", "/login", None, None).await;
    let cookie = admin.cookie().unwrap();
    let csrf = admin.csrf();
    let reply = request(
        &f,
        "POST",
        "/login",
        Some(&cookie),
        Some(format!(
            "username=adminzxc&password=correct+horse&csrf_token={csrf}&next=%2F"
        )),
    )
    .await;
    let session = reply.cookie().unwrap();
    let page = request(&f, "GET", "/admin/viewconfig", Some(&session), None).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("value=\"Pustaka\""));
    assert!(page.body.contains("value=\"30\""));
    assert!(!page.body.contains("value=\"4217\""));
    // show bits: 4217 has SIDEBAR_RECENT (512), 256, 128, 64, 32, 8, 2, 1... render one of each state.
    if !page.body.contains("name=\"show_32\" checked") {
        let at = page.body.find("show_").unwrap_or(0);
        panic!(
            "{}",
            &page.body[at.saturating_sub(200)..(at + 600).min(page.body.len())]
        );
    }
    assert!(page.body.contains("name=\"show_32\" checked"));
    assert!(page.body.contains("name=\"show_16\" checked"));
    assert!(!page.body.contains("name=\"show_128\" checked"));
    // default_role 262 = upload + download + viewer, so the admin bit is off and the others on.
    assert!(!page.body.contains("name=\"admin_role\" checked"));
    assert!(page.body.contains("name=\"download_role\" checked"));
    assert!(page.body.contains("name=\"upload_role\" checked"));
    assert!(page.body.contains("name=\"viewer_role\" checked"));
    assert!(!page.body.contains("name=\"edit_role\" checked"));
    assert!(
        page.body
            .contains("<option value=\"id\" selected>Indonesia</option>")
    );
    assert!(
        page.body
            .contains("<option value=\"pt_BR\">Português (brasil)</option>")
    );
    assert!(
        page.body
            .contains("<option value=\"all\" selected>Tampilkan Semua</option>")
    );
    assert!(page.body.contains("<option value=\"1\">Read flag</option>"));
    assert!(
        page.body.contains("<option value=\"0\" selected></option>"),
        "no read column"
    );
    assert!(
        !page.body.contains("Gone"),
        "a deleted column is not offered"
    );
    assert!(!page.body.contains("Count"), "an int column is not offered");
    assert!(
        !page
            .body
            .contains("<option value=\"2\" selected>Access</option>")
    );
    assert!(
        page.body.contains(">Access</option>"),
        "the text column is offered"
    );
    assert!(page.body.contains("value=\"Seed\""));
    assert!(page.body.contains("value=\"Junk\""));
}

async fn sign_in_expect_forbidden(f: &Fixture) -> bool {
    let page = request(f, "GET", "/login", None, None).await;
    let cookie = page.cookie().unwrap();
    let csrf = page.csrf();
    let reply = request(
        f,
        "POST",
        "/login",
        Some(&cookie),
        Some(format!(
            "username=hermes&password=correct+horse&csrf_token={csrf}&next=%2F"
        )),
    )
    .await;
    let session = reply.cookie().unwrap();
    let page = request(f, "GET", "/admin/viewconfig", Some(&session), None).await;
    page.status == StatusCode::FORBIDDEN
}

#[tokio::test]
async fn saving_writes_every_field_stamps_flask_and_audits() {
    let f = fixture();
    let (session, csrf) = sign_in(&f, "adminzxc").await;
    let before: i64 = row(&f, "SELECT stamp FROM rust_changes WHERE id = 1");
    let body = format!(
        "csrf_token={csrf}&config_calibre_web_title=+Baru+&config_books_per_page=40&config_random_books=5\
         &config_authors_max=7&config_theme=0&config_columns_to_ignore=%5Eignore%24&config_read_column=1\
         &config_restricted_column=2&config_title_regex=%5EA%5Cs&admin_role=on&download_role=on&edit_role=on\
         &show_32=on&show_256=on&Show_detail_random=on&config_default_locale=pt_BR&config_default_language=ind"
    );
    let reply = request(&f, "POST", "/admin/viewconfig", Some(&session), Some(body)).await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER);
    assert_eq!(reply.location(), "/admin/viewconfig?done=1");
    let conn = Connection::open(&f.app_db).unwrap();
    type Saved = (
        String,
        i64,
        i64,
        i64,
        i64,
        String,
        i64,
        i64,
        String,
        i64,
        i64,
        String,
        String,
    );
    let (title, per_page, random, authors, theme, ignore, read, restricted, regex, role, show, locale, language): Saved =
        conn
        .query_row(
            "SELECT config_calibre_web_title, config_books_per_page, config_random_books, config_authors_max,
                    config_theme, config_columns_to_ignore, config_read_column, config_restricted_column,
                    config_title_regex, config_default_role, config_default_show, config_default_locale,
                    config_default_language FROM settings",
            [],
            |r| {
                Ok((
                    r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?,
                    r.get(8)?, r.get(9)?, r.get(10)?, r.get(11)?, r.get(12)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(title, "Baru");
    assert_eq!((per_page, random, authors, theme), (40, 5, 7, 0));
    assert_eq!(ignore, "^ignore$");
    assert_eq!((read, restricted), (1, 2));
    assert_eq!(regex, "^A\\s");
    assert_eq!(role, 1 | 2 | 8);
    assert_eq!(show, 32 + 256 + 1);
    assert_eq!((locale.as_str(), language.as_str()), ("pt_BR", "ind"));
    let after: i64 = row(&f, "SELECT stamp FROM rust_changes WHERE id = 1");
    assert_eq!(after, before + 1, "Flask is told to reload");
    let audit: i64 = row(
        &f,
        "SELECT COUNT(*) FROM audit_log WHERE resource_type = 'config' AND resource_id = 'ui'",
    );
    assert_eq!(audit, 1);
}

#[tokio::test]
async fn invalid_columns_and_numbers_are_refused_and_nothing_is_written() {
    let f = fixture();
    let (session, csrf) = sign_in(&f, "adminzxc").await;
    let before: i64 = row(&f, "SELECT stamp FROM rust_changes WHERE id = 1");
    for (body, expected) in [
        (
            format!("csrf_token={csrf}&config_read_column=3&config_books_per_page=30"),
            "Kolom+Baca+Tidak+Valid",
        ),
        (
            format!("csrf_token={csrf}&config_restricted_column=1&config_books_per_page=30"),
            "Kolom+Batasan+Tidak+Valid",
        ),
        (
            format!(
                "csrf_token={csrf}&config_read_column=0&config_restricted_column=0&config_books_per_page=abc"
            ),
            "config_books_per_page+must+be+a+number",
        ),
        (
            format!(
                "csrf_token={csrf}&config_read_column=0&config_restricted_column=0&config_theme=9"
            ),
            "Tema+Tidak+Valid",
        ),
    ] {
        let reply = request(&f, "POST", "/admin/viewconfig", Some(&session), Some(body)).await;
        assert_eq!(reply.status, StatusCode::SEE_OTHER);
        assert!(
            reply
                .location()
                .starts_with(&format!("/admin/viewconfig?error={expected}")),
            "{}",
            reply.location()
        );
    }
    let after: i64 = row(&f, "SELECT stamp FROM rust_changes WHERE id = 1");
    assert_eq!(after, before, "a refused form writes nothing");
    assert_eq!(
        row::<String>(&f, "SELECT config_calibre_web_title FROM settings"),
        "Pustaka"
    );
}

#[tokio::test]
async fn a_form_without_the_csrf_token_is_refused() {
    let f = fixture();
    let (session, _) = sign_in(&f, "adminzxc").await;
    let before: i64 = row(&f, "SELECT stamp FROM rust_changes WHERE id = 1");
    let reply = request(
        &f,
        "POST",
        "/admin/viewconfig",
        Some(&session),
        Some("config_calibre_web_title=Hacked".to_owned()),
    )
    .await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER);
    assert_eq!(reply.location(), "/admin/viewconfig?error=csrf");
    assert_eq!(
        row::<i64>(&f, "SELECT stamp FROM rust_changes WHERE id = 1"),
        before
    );
}

#[tokio::test]
async fn the_restriction_templates_add_save_and_remove_by_index() {
    let f = fixture();
    let (session, csrf) = sign_in(&f, "adminzxc").await;
    let post = |body: String| {
        request(
            &f,
            "POST",
            "/admin/viewconfig/restrictions",
            Some(&session),
            Some(body),
        )
    };
    let add = format!("csrf_token={csrf}&kind=tags&side=allow&op=add&element=Zine");
    assert_eq!(post(add).await.location(), "/admin/viewconfig?done=1");
    assert_eq!(
        row::<String>(&f, "SELECT config_allowed_tags FROM settings"),
        "Seed,Zine"
    );
    // "Seed" is index 0: save replaces it in place.
    let save = format!("csrf_token={csrf}&kind=tags&side=allow&op=save&index=0&element=Benih");
    post(save).await;
    assert_eq!(
        row::<String>(&f, "SELECT config_allowed_tags FROM settings"),
        "Benih,Zine"
    );
    let remove = format!("csrf_token={csrf}&kind=tags&side=allow&op=remove&index=0");
    post(remove).await;
    assert_eq!(
        row::<String>(&f, "SELECT config_allowed_tags FROM settings"),
        "Zine"
    );
    // A denied column value, then the empty list.
    let add = format!("csrf_token={csrf}&kind=columns&side=deny&op=add&element=Restricted");
    post(add).await;
    assert_eq!(
        row::<String>(&f, "SELECT config_denied_column_value FROM settings"),
        "Restricted"
    );
    let remove = format!("csrf_token={csrf}&kind=columns&side=deny&op=remove&index=0");
    post(remove).await;
    assert_eq!(
        row::<String>(&f, "SELECT config_denied_column_value FROM settings"),
        ""
    );
    let audits: i64 = row(
        &f,
        "SELECT COUNT(*) FROM audit_log WHERE resource_type = 'restriction'",
    );
    assert_eq!(audits, 5);
    // An unknown list is refused without a write.
    let bad = format!("csrf_token={csrf}&kind=tags&side=other&op=add&element=X");
    let reply = post(bad).await;
    assert!(reply.location().starts_with("/admin/viewconfig?error="));
}

#[tokio::test]
async fn the_result_of_a_save_is_shown_once_in_the_admin_language() {
    let f = fixture();
    let (session, _) = sign_in(&f, "adminzxc").await;
    let done = request(&f, "GET", "/admin/viewconfig?done=1", Some(&session), None).await;
    assert_eq!(done.status, StatusCode::OK);
    assert!(done.body.contains("id=\"viewconfig-result\""));
    assert!(done.body.contains("Konfigurasi Calibre-Web diperbarui"));
    assert!(done.body.contains("flash-success"));
    let error = request(
        &f,
        "GET",
        "/admin/viewconfig?error=csrf",
        Some(&session),
        None,
    )
    .await;
    assert!(error.body.contains("Token CSRF hilang atau tidak valid."));
    assert!(error.body.contains("flash-error"));
    // A form message passes through as written.
    let refused = request(
        &f,
        "GET",
        "/admin/viewconfig?error=Kolom+Baca+Tidak+Valid",
        Some(&session),
        None,
    )
    .await;
    assert!(refused.body.contains("Kolom Baca Tidak Valid"));
}

#[tokio::test]
async fn the_rebuild_button_drops_the_request_file_that_rebuildd_watches() {
    let f = fixture();
    let anonymous = request(&f, "POST", "/admin/rebuild", None, Some(String::new())).await;
    assert_eq!(anonymous.status, StatusCode::SEE_OTHER);
    assert!(anonymous.location().starts_with("/login?next="));

    // A signed-in account without the admin role is refused.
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
    let refused = request(
        &f,
        "POST",
        "/admin/rebuild",
        Some(&hermes),
        Some(String::new()),
    )
    .await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);

    let status_dir = f.app_db.parent().unwrap().join("rebuild-run");
    std::fs::create_dir_all(&status_dir).unwrap();
    // SAFETY: only this test reads REBUILD_STATUS_FILE, before any thread of it could race.
    unsafe {
        std::env::set_var(
            "REBUILD_STATUS_FILE",
            status_dir.join("rebuild-status.json"),
        )
    };
    let (session, csrf) = sign_in(&f, "adminzxc").await;
    let request_file = f.app_db.parent().unwrap().join("rebuild-request");
    // No token: nothing is written.
    let without = request(
        &f,
        "POST",
        "/admin/rebuild",
        Some(&session),
        Some(String::new()),
    )
    .await;
    assert_eq!(without.status, StatusCode::SEE_OTHER);
    assert_eq!(without.location(), "/admin/view?rebuild=csrf");
    assert!(!request_file.exists(), "a refused click writes nothing");

    let queued = request(
        &f,
        "POST",
        "/admin/rebuild",
        Some(&session),
        Some(format!("csrf_token={csrf}")),
    )
    .await;
    assert_eq!(queued.status, StatusCode::SEE_OTHER);
    assert_eq!(queued.location(), "/admin/view?rebuild=queued");
    let stamp = std::fs::read_to_string(&request_file).unwrap();
    assert!(stamp.contains("adminzxc"), "{stamp}");
    let audits: i64 = row(
        &f,
        "SELECT COUNT(*) FROM audit_log WHERE action = 'rebuild' AND resource_type = 'frontend'",
    );
    assert_eq!(audits, 1);

    // The click is a task the admin can see in /tasks, and it follows the daemon's status file to its end.
    let tasks = request(&f, "GET", "/tasks/rows", Some(&session), None).await;
    assert!(tasks.body.contains("Frontend rebuild"), "{}", tasks.body);
    let stamp = std::fs::read_to_string(&request_file).unwrap();
    std::fs::write(
        status_dir.join("rebuild-status.json"),
        serde_json::json!({"state":"done","message":"Frontend rebuilt and recreated","request":stamp.trim()}).to_string(),
    )
    .unwrap();
    let mut finished = String::new();
    for _ in 0..40 {
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        finished = request(&f, "GET", "/tasks/rows", Some(&session), None)
            .await
            .body;
        if finished.contains("Frontend rebuilt and recreated") {
            break;
        }
    }
    assert!(
        finished.contains("Frontend rebuilt and recreated"),
        "{finished}"
    );
}

#[tokio::test]
async fn dashboard_limits_private_data_and_issues_a_session_bound_worker_form() {
    let f = fixture();
    let path = "/api/admin/dashboard";
    let guest = request(&f, "GET", path, None, None).await;
    assert_eq!(guest.status, StatusCode::UNAUTHORIZED);
    assert_eq!(guest.headers[header::CACHE_CONTROL], "private, no-store");
    let login = request(&f, "GET", "/login", None, None).await;
    let other = request(
        &f,
        "POST",
        "/login",
        login.cookie().as_deref(),
        Some(format!(
            "username=hermes&password=correct+horse&csrf_token={}",
            login.csrf()
        )),
    )
    .await;
    let limited = request(&f, "GET", path, other.cookie().as_deref(), None).await;
    let account: serde_json::Value = serde_json::from_str(&limited.body).unwrap();
    assert_eq!(account["name"], "hermes");
    assert_eq!(account["admin"], false);
    assert!(account.get("dashboard").is_none());
    assert!(!limited.body.contains("a@example.org"));
    let (session, _) = sign_in(&f, "adminzxc").await;
    let full = request(&f, "GET", path, Some(&session), None).await;
    assert_eq!(full.headers["cloudflare-cdn-cache-control"], "no-store");
    assert_eq!(full.headers[header::CACHE_CONTROL], "private, no-store");
    let body: serde_json::Value = serde_json::from_str(&full.body).unwrap();
    let data = &body["dashboard"];
    assert!(
        data["users"]
            .as_array()
            .unwrap()
            .iter()
            .any(|u| u["email"] == "a@example.org")
    );
    let token = data["csrf"].as_str().unwrap();
    for (csrf, workers, expected) in [("bad", 2, "csrf"), (token, 0, "error"), (token, 2, "saved")]
    {
        let result = request(
            &f,
            "POST",
            "/admin/queue-workers",
            Some(&session),
            Some(format!("csrf_token={csrf}&workers={workers}")),
        )
        .await;
        assert_eq!(result.location(), format!("/admin/view?workers={expected}"));
    }
    let updated = request(&f, "GET", path, Some(&session), None).await;
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&updated.body).unwrap()["dashboard"]["workers"],
        2
    );
}

/// Bulk compression can delete originals: it must refuse without admin, CSRF, a selection or the confirmation.
#[tokio::test]
async fn bulk_pdf_compression_queues_only_confirmed_replacements() {
    let f = fixture();
    let url = "/admin/pdf-audit/bulk/compress";
    let anonymous = request(&f, "POST", url, None, Some("ids=1".into())).await;
    assert_eq!(anonymous.status, StatusCode::SEE_OTHER);
    assert!(anonymous.location().starts_with("/login"));

    let (session, csrf) = sign_in(&f, "adminzxc").await;
    let post = async |body: String| {
        request(&f, "POST", url, Some(&session), Some(body))
            .await
            .location()
            .to_owned()
    };
    assert_eq!(post("ids=1".into()).await, "/admin/pdf-audit?csrf=1");
    assert!(
        post(format!("csrf_token={csrf}"))
            .await
            .contains("error=Tick+at+least")
    );
    assert!(
        post(format!("csrf_token={csrf}&ids=1&ids=2&replace=1"))
            .await
            .contains("error=Tick+the+box")
    );
    let many: String = (1..=101).map(|id| format!("&ids={id}")).collect();
    assert!(
        post(format!("csrf_token={csrf}{many}"))
            .await
            .contains("error=At+most")
    );
    assert_eq!(
        post(format!(
            "csrf_token={csrf}&ids=1&ids=2&replace=1&confirm=yes"
        ))
        .await,
        "/admin/pdf-audit?compressing=1"
    );
}
