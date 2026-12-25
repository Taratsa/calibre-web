//! Visitor reports: the anonymous `POST /api/report` and the administrator's `/admin/reports` queue.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use rusqlite::Connection;
use std::sync::Arc;
use taratsa_backend::{AppState, router};
use tempfile::TempDir;
use tower::ServiceExt;

const KEY: &[u8] = b"report-test-secret-key-0123456789012";
const PASSWORD_HASH: &str = "scrypt:32768:8:1$1yLzFeV2rbxMEaDC$948a24aa72cd2c4e8a079a0417a5140870e49c11175916e081f85da20862a206b2b8a881e821aa50c92e5d6405bdd39939e36c2ee9463a9f93cf6a8e474d0180";

struct Fixture {
    #[allow(dead_code)]
    dir: TempDir,
    app: axum::Router,
    app_db: std::path::PathBuf,
}

fn fixture() -> Fixture {
    let dir = TempDir::new().unwrap();
    let library = dir.path().join("library");
    std::fs::create_dir_all(&library).unwrap();
    // Book 11 carries a tag the guest may not see.
    Connection::open(library.join("metadata.db"))
        .unwrap()
        .execute_batch(
            "CREATE TABLE books (id INTEGER PRIMARY KEY, title TEXT NOT NULL);
             CREATE TABLE tags (id INTEGER PRIMARY KEY, name TEXT);
             CREATE TABLE books_tags_link (id INTEGER PRIMARY KEY, book INTEGER, tag INTEGER);
             CREATE TABLE languages (id INTEGER PRIMARY KEY, lang_code TEXT);
             CREATE TABLE books_languages_link (id INTEGER PRIMARY KEY, book INTEGER, lang_code INTEGER);
             INSERT INTO books VALUES (10, 'Book <One>'), (11, 'Hidden');
             INSERT INTO tags VALUES (1, 'Rahasia');
             INSERT INTO books_tags_link (book, tag) VALUES (11, 1);",
        )
        .unwrap();
    let app_db = dir.path().join("app.db");
    let app = Connection::open(&app_db).unwrap();
    app.execute_batch(include_str!("data/app_schema.sql"))
        .unwrap();
    app.execute_batch(&format!(
        "INSERT INTO settings (id, mail_server, config_calibre_dir, config_calibre_web_title, config_anonbrowse,
             config_default_role, config_default_show, config_default_locale, config_default_language, config_uploading,
             config_allowed_tags, config_denied_tags, config_allowed_column_value, config_denied_column_value,
             config_books_per_page, config_random_books, config_authors_max, config_theme, config_columns_to_ignore,
             config_read_column, config_restricted_column, config_title_regex, config_login_type,
             config_calibre_split, config_calibre_split_dir, config_trustedhosts, config_binariesdir, config_kepubifypath,
             config_use_google_drive, config_embed_metadata, config_unicode_filename, config_remote_login,
             config_allow_reverse_proxy_header_login, config_reverse_proxy_login_header_name)
           VALUES (1, 'mail.example.org', '{lib}', 'Pustaka', 1, 262, 4217, 'id', 'all', 1,
                   '', '', '', '', 30, 10, 0, 1, '', 0, 0, '', 0, 0, '', '', '', '', 0, 0, 0, 0, 0, '');
         INSERT INTO flask_settings (flask_session_key) VALUES (x'0707070707070707070707070707070707070707070707070707070707070707');
         INSERT INTO user (id, name, email, role, password, locale, sidebar_view, default_language, denied_tags, view_settings, kobo_only_shelves_sync)
           VALUES (1, 'adminzxc', 'a@example.org', 479, '{PASSWORD_HASH}', 'en', 4217, 'all', '', '{{}}', 0),
                  (2, 'Guest', 'no@email', 290, '', 'id', 20553, 'all', 'Rahasia', '{{}}', 0),
                  (7, 'editor', 'e@example.org', 8, '{PASSWORD_HASH}', 'en', 4217, 'all', '', '{{}}', 0);",
        lib = library.display(),
    ))
    .unwrap();
    drop(app);
    taratsa_backend::authdb::ensure_schema(&app_db);
    let mut state = Arc::new(AppState::new(app_db.clone(), 1));
    {
        let state = Arc::get_mut(&mut state).unwrap();
        state.secret_key_override = Some(KEY.to_vec());
        state.umami_url = None;
    }
    Fixture {
        app: router(state),
        app_db,
        dir,
    }
}

struct Reply {
    status: StatusCode,
    cookie: Option<String>,
    location: String,
    body: String,
}

impl Reply {
    fn csrf(&self) -> String {
        let marker = "name=\"csrf_token\" value=\"";
        let start = self.body.find(marker).expect("a CSRF token") + marker.len();
        self.body[start..].split('"').next().unwrap().to_owned()
    }
}

async fn call(
    f: &Fixture,
    method: &str,
    uri: &str,
    ip: &str,
    cookie: Option<&str>,
    body: Option<String>,
) -> Reply {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, "pustaka.example")
        .header(header::USER_AGENT, "report-tests")
        .header("x-forwarded-for", ip);
    if let Some(cookie) = cookie {
        builder = builder.header(header::COOKIE, cookie);
    }
    if body.is_some() {
        builder = builder.header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
    }
    let request = builder
        .body(body.map_or_else(Body::empty, Body::from))
        .unwrap();
    let response = f.app.clone().oneshot(request).await.unwrap();
    let (parts, body) = response.into_parts();
    let pairs: Vec<String> = parts
        .headers
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .map(|c| c.split(';').next().unwrap_or("").to_owned())
        .filter(|pair| !pair.ends_with('='))
        .collect();
    Reply {
        status: parts.status,
        cookie: (!pairs.is_empty()).then(|| pairs.join("; ")),
        location: parts
            .headers
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_owned(),
        body: String::from_utf8_lossy(&body.collect().await.unwrap().to_bytes()).into_owned(),
    }
}

async fn report(f: &Fixture, ip: &str, body: &str) -> Reply {
    call(f, "POST", "/api/report", ip, None, Some(body.to_owned())).await
}

async fn login(f: &Fixture, user: &str) -> String {
    let page = call(f, "GET", "/login", "203.0.113.1", None, None).await;
    let cookie = page.cookie.clone().expect("anonymous session");
    let body = format!(
        "username={user}&password=correct+horse&csrf_token={}&next=%2F",
        page.csrf()
    );
    let reply = call(
        f,
        "POST",
        "/login",
        "203.0.113.1",
        Some(&cookie),
        Some(body),
    )
    .await;
    assert_eq!(reply.status, StatusCode::FOUND, "{}", reply.body);
    reply.cookie.expect("the logged-in session")
}

fn stored(f: &Fixture) -> i64 {
    Connection::open(&f.app_db)
        .unwrap()
        .query_row("SELECT count(*) FROM book_report", [], |row| row.get(0))
        .unwrap()
}

#[tokio::test]
async fn a_report_is_validated_stored_and_reviewed_by_an_administrator_only() {
    let f = fixture();
    let good = "book=10&kind=metadata&message=Tahun+terbit+%3Cb%3Esalah%3C%2Fb%3E";

    for (body, status, code) in [
        ("book=x&kind=metadata&message=0123456789", 400, "book"),
        ("book=10&kind=spam&message=0123456789", 400, "kind"),
        ("book=10&kind=metadata&message=pendek", 400, "message"),
        ("book=10&kind=license&message=0123456789", 400, "email"),
        (
            "book=10&kind=metadata&message=0123456789&email=a+b%40c.id",
            400,
            "email",
        ),
        ("book=99&kind=metadata&message=0123456789", 404, "book"),
        ("book=11&kind=metadata&message=0123456789", 404, "book"),
    ] {
        let reply = report(&f, "198.51.100.1", body).await;
        assert_eq!(reply.status.as_u16(), status, "{body}: {}", reply.body);
        assert!(reply.body.contains(code), "{body}: {}", reply.body);
        // Only the two visibility checks count against the address.
    }
    let trapped = report(&f, "198.51.100.2", &format!("{good}&website=spam")).await;
    assert_eq!(trapped.status, StatusCode::CREATED);
    assert_eq!(stored(&f), 0);

    for _ in 0..5 {
        assert_eq!(
            report(&f, "198.51.100.3", good).await.status,
            StatusCode::CREATED
        );
    }
    assert_eq!(
        report(&f, "198.51.100.3", good).await.status,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(
        report(
            &f,
            "198.51.100.4",
            "book=10&kind=license&message=Hak+cipta+saya&email=pemilik%40example.org"
        )
        .await
        .status,
        StatusCode::CREATED
    );
    assert_eq!(stored(&f), 6);

    let anonymous = call(&f, "GET", "/admin/reports", "203.0.113.2", None, None).await;
    assert_eq!(anonymous.status, StatusCode::SEE_OTHER);
    let editor = login(&f, "editor").await;
    let refused = call(
        &f,
        "GET",
        "/admin/reports",
        "203.0.113.3",
        Some(&editor),
        None,
    )
    .await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);

    let admin = login(&f, "adminzxc").await;
    let queue = call(
        &f,
        "GET",
        "/admin/reports",
        "203.0.113.4",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(queue.status, StatusCode::OK, "{}", queue.body);
    assert!(queue.body.contains("Book &lt;One&gt;") && !queue.body.contains("<b>salah"));
    assert!(queue.body.contains("pemilik@example.org"));
    let token = queue.csrf();

    let act = |action: &str, token: &str| {
        let (uri, body) = (
            format!("/admin/reports/1/{action}"),
            format!("csrf_token={token}&status=open"),
        );
        let (f, admin) = (&f, admin.clone());
        async move { call(f, "POST", &uri, "203.0.113.4", Some(&admin), Some(body)).await }
    };
    assert!(
        act("resolve", "wrong")
            .await
            .location
            .contains("error=csrf")
    );
    // An open report cannot be deleted.
    assert!(
        act("delete", &token)
            .await
            .location
            .contains("error=conflict")
    );
    assert_eq!(
        act("resolve", &token).await.location,
        "/admin/reports?status=open"
    );
    assert!(
        act("resolve", &token)
            .await
            .location
            .contains("error=conflict")
    );
    assert_eq!(
        act("delete", &token).await.location,
        "/admin/reports?status=open"
    );
    assert_eq!(stored(&f), 5);

    // With Turnstile configured a report without a token is refused (before any request to Cloudflare).
    // SAFETY: this is the only test in this binary, so nothing else reads the environment concurrently.
    unsafe {
        std::env::set_var("TURNSTILE_SITE_KEY", "site");
        std::env::set_var("TURNSTILE_SECRET_KEY", "secret");
    }
    let guarded = fixture();
    let reply = report(&guarded, "198.51.100.9", good).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert!(reply.body.contains("captcha"), "{}", reply.body);
    assert_eq!(stored(&guarded), 0);
}
